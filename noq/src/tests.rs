#![cfg(all(feature = "rustls", any(feature = "aws-lc-rs", feature = "ring")))]

#[cfg(all(feature = "aws-lc-rs", not(feature = "ring")))]
use rustls::crypto::aws_lc_rs::default_provider;
#[cfg(feature = "ring")]
use rustls::crypto::ring::default_provider;
use testresult::TestResult;
use tokio_stream::StreamExt;

use std::{
    convert::TryInto,
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    num::NonZeroUsize,
    pin::{Pin, pin},
    str,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll, RawWaker, RawWakerVTable, Waker},
};

use crate::SocketRoute;
use crate::runtime::{AsyncTimer, AsyncUdpSocket, AsyncUdpSocketNext, TokioRuntime, UdpReceiver};
use crate::{Duration, Instant};
use bytes::Bytes;
use proto::{
    ConnectionError, FourTuple, PathId, PathStatus, RandomConnectionIdGenerator, StreamAffinity,
    crypto::rustls::QuicClientConfig,
};
use rand::{Rng, SeedableRng, rngs::StdRng};
use rustls::{
    RootCertStore,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};
use tokio::runtime::{Builder, Runtime};
use tracing::instrument::Instrument as _;
use tracing::{error_span, info, info_span};
use tracing_subscriber::EnvFilter;

use super::{ClientConfig, Endpoint, EndpointConfig, RecvStream, SendStream, TransportConfig};

/// Detect if running under Wine (test helper).
///
/// Uses environment variables to avoid pulling in `windows-sys` as a dev-dependency.
fn is_wine() -> bool {
    std::env::var_os("WINELOADER").is_some() || std::env::var_os("WINEPREFIX").is_some()
}

#[test]
fn handshake_timeout() {
    let _guard = subscribe();
    let runtime = rt_threaded();
    let client = {
        let _guard = runtime.enter();
        Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap()
    };

    // Avoid NoRootAnchors error
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert.cert.into()).unwrap();

    let mut client_config = ClientConfig::with_root_certificates(Arc::new(roots)).unwrap();
    const IDLE_TIMEOUT: Duration = Duration::from_millis(500);
    let mut transport_config = TransportConfig::default();
    transport_config
        .max_idle_timeout(Some(IDLE_TIMEOUT.try_into().unwrap()))
        .initial_rtt(Duration::from_millis(10));
    client_config.transport_config(Arc::new(transport_config));

    let start = Instant::now();
    runtime.block_on(async move {
        match client
            .connect_with(
                client_config,
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1),
                "localhost",
            )
            .unwrap()
            .await
        {
            Err(ConnectionError::TimedOut) => {}
            Err(e) => panic!("unexpected error: {e:?}"),
            Ok(_) => panic!("unexpected success"),
        }
    });
    let dt = start.elapsed();
    assert!(dt > IDLE_TIMEOUT && dt < 2 * IDLE_TIMEOUT);
}

#[tokio::test]
async fn close_endpoint() {
    let _guard = subscribe();

    // Avoid NoRootAnchors error
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert.cert.into()).unwrap();

    let endpoint = Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    endpoint
        .set_default_client_config(ClientConfig::with_root_certificates(Arc::new(roots)).unwrap());

    let conn = endpoint
        .connect(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234),
            "localhost",
        )
        .unwrap();

    tokio::spawn(async move {
        let _ = conn.await;
    });

    let conn = endpoint
        .connect(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234),
            "localhost",
        )
        .unwrap();
    endpoint.close(0u32.into(), &[]);
    match conn.await {
        Err(ConnectionError::LocallyClosed) => (),
        Err(e) => panic!("unexpected error: {e}"),
        Ok(_) => {
            panic!("unexpected success");
        }
    }
}

#[test]
fn endpoint_shutdown_wakes_waiters() {
    let runtime = rt_basic();
    let (endpoint, _connecting) = {
        let _guard = runtime.enter();
        let endpoint = endpoint();
        let connecting = endpoint
            .connect(endpoint.local_addr().unwrap(), "localhost")
            .unwrap();
        (endpoint, connecting)
    };

    // `wait_*` should never resolve on its own, because we never drive the connection.
    // So it should only resolve because the endpoint driver was dropped.
    let mut draining = pin!(endpoint.wait_all_draining());
    let mut idle = pin!(endpoint.wait_idle());
    let (draining_waker, draining_wakes) = new_count_waker();
    let (idle_waker, idle_wakes) = new_count_waker();
    let mut draining_cx = Context::from_waker(&draining_waker);
    let mut idle_cx = Context::from_waker(&idle_waker);
    assert!(draining.as_mut().poll(&mut draining_cx).is_pending());
    assert!(idle.as_mut().poll(&mut idle_cx).is_pending());

    drop(runtime);

    assert!(draining_wakes.wakes() > 0, "draining waiter was not woken");
    assert!(idle_wakes.wakes() > 0, "idle waiter was not woken");
    assert!(draining.as_mut().poll(&mut draining_cx).is_ready());
    assert!(idle.as_mut().poll(&mut idle_cx).is_ready());
}

#[test]
fn local_addr() {
    let socket = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let addr = socket.local_addr().unwrap();
    let runtime = rt_basic();
    let ep = {
        let _guard = runtime.enter();
        Endpoint::new(Default::default(), None, socket, Arc::new(TokioRuntime)).unwrap()
    };
    assert_eq!(
        addr,
        ep.local_addr()
            .expect("Could not obtain our local endpoint")
    );
}

#[test]
fn read_after_close() {
    let _guard = subscribe();
    let runtime = rt_basic();
    let endpoint = {
        let _guard = runtime.enter();
        endpoint()
    };

    const MSG: &[u8] = b"goodbye!";
    let endpoint2 = endpoint.clone();
    runtime.spawn(async move {
        let new_conn = endpoint2
            .accept()
            .await
            .expect("endpoint")
            .await
            .expect("connection");
        let mut s = new_conn.open_uni().await.unwrap();
        s.write_all(MSG).await.unwrap();
        s.finish().unwrap();
        // Wait for the stream to be closed, one way or another.
        _ = s.stopped().await;
    });
    runtime.block_on(async move {
        let new_conn = endpoint
            .connect(endpoint.local_addr().unwrap(), "localhost")
            .unwrap()
            .await
            .expect("connect");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut stream = new_conn.accept_uni().await.expect("incoming streams");
        let msg = stream.read_to_end(usize::MAX).await.expect("read_to_end");
        assert_eq!(msg, MSG);
    });
}

#[test]
fn export_keying_material() {
    let _guard = subscribe();
    let runtime = rt_basic();
    let endpoint = {
        let _guard = runtime.enter();
        endpoint()
    };

    runtime.block_on(async move {
        let outgoing_conn_fut = tokio::spawn({
            let endpoint = endpoint.clone();
            async move {
                endpoint
                    .connect(endpoint.local_addr().unwrap(), "localhost")
                    .unwrap()
                    .await
                    .expect("connect")
            }
        });
        let incoming_conn_fut = tokio::spawn({
            let endpoint = endpoint.clone();
            async move {
                endpoint
                    .accept()
                    .await
                    .expect("endpoint")
                    .await
                    .expect("connection")
            }
        });
        let outgoing_conn = outgoing_conn_fut.await.unwrap();
        let incoming_conn = incoming_conn_fut.await.unwrap();
        let mut i_buf = [0u8; 64];
        incoming_conn
            .export_keying_material(&mut i_buf, b"asdf", b"qwer")
            .unwrap();
        let mut o_buf = [0u8; 64];
        outgoing_conn
            .export_keying_material(&mut o_buf, b"asdf", b"qwer")
            .unwrap();
        assert_eq!(&i_buf[..], &o_buf[..]);
    });
}

#[tokio::test]
async fn ip_blocking() {
    let _guard = subscribe();
    let endpoint_factory = EndpointFactory::new();
    let client_1 = endpoint_factory.endpoint("client_1");
    let client_1_addr = client_1.local_addr().unwrap();
    let client_2 = endpoint_factory.endpoint("client_2");
    let server = endpoint_factory.endpoint("server");
    let server_addr = server.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        loop {
            let accepting = server.accept().await.unwrap();
            if accepting.remote_address() == client_1_addr {
                accepting.refuse();
            } else if accepting.remote_address_validated() {
                accepting.await.expect("connection");
            } else {
                accepting.retry().unwrap();
            }
        }
    });
    tokio::join!(
        async move {
            let e = client_1
                .connect(server_addr, "localhost")
                .unwrap()
                .await
                .expect_err("server should have blocked this");
            assert!(
                matches!(e, ConnectionError::ConnectionClosed(_)),
                "wrong error"
            );
        },
        async move {
            client_2
                .connect(server_addr, "localhost")
                .unwrap()
                .await
                .expect("connect");
        }
    );
    server_task.abort();
}

/// Construct an endpoint suitable for connecting to itself
fn endpoint() -> Endpoint {
    EndpointFactory::new().endpoint("ep")
}

fn endpoint_with_config(transport_config: TransportConfig) -> Endpoint {
    EndpointFactory::new().endpoint_with_config("ep", transport_config)
}

/// Constructs endpoints suitable for connecting to themselves and each other
struct EndpointFactory {
    cert: rcgen::CertifiedKey<rcgen::KeyPair>,
    endpoint_config: EndpointConfig,
}

impl EndpointFactory {
    fn new() -> Self {
        Self {
            cert: rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap(),
            endpoint_config: EndpointConfig::default(),
        }
    }

    fn endpoint(&self, name: impl Into<String>) -> Endpoint {
        self.endpoint_with_config(name, TransportConfig::default())
    }

    fn endpoint_with_config(
        &self,
        name: impl Into<String>,
        transport_config: TransportConfig,
    ) -> Endpoint {
        self.endpoint_with_runtime(name, transport_config, Arc::new(TokioRuntime))
    }

    fn endpoint_with_runtime(
        &self,
        name: impl Into<String>,
        transport_config: TransportConfig,
        runtime: Arc<dyn crate::runtime::Runtime>,
    ) -> Endpoint {
        let span = info_span!("dummy");
        span.record("otel.name", name.into());
        let _guard = span.entered();
        let transport_config = Arc::new(transport_config);
        let mut server_config = self.server_config();
        server_config.transport_config(transport_config.clone());

        let endpoint = Endpoint::new(
            self.endpoint_config.clone(),
            Some(server_config),
            UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap(),
            runtime,
        )
        .unwrap();
        let mut client_config = self.client_config();
        client_config.transport_config(transport_config);
        endpoint.set_default_client_config(client_config);

        endpoint
    }

    /// A client-only endpoint on `socket`, trusting this factory's certificate
    fn endpoint_with_socket(&self, name: impl Into<String>, socket: UdpSocket) -> Endpoint {
        let span = info_span!("dummy");
        span.record("otel.name", name.into());
        let _guard = span.entered();
        let endpoint = Endpoint::new(
            self.endpoint_config.clone(),
            None,
            socket,
            Arc::new(TokioRuntime),
        )
        .unwrap();
        endpoint.set_default_client_config(self.client_config());
        endpoint
    }

    fn server_config(&self) -> crate::ServerConfig {
        let key = PrivateKeyDer::Pkcs8(self.cert.signing_key.serialize_der().into());
        crate::ServerConfig::with_single_cert(vec![self.cert.cert.der().clone()], key).unwrap()
    }

    fn client_config(&self) -> ClientConfig {
        let mut roots = RootCertStore::empty();
        roots.add(self.cert.cert.der().clone()).unwrap();
        ClientConfig::with_root_certificates(Arc::new(roots)).unwrap()
    }
}

#[tokio::test]
async fn zero_rtt() {
    let _guard = subscribe();
    let endpoint = endpoint();

    const MSG0: &[u8] = b"zero";
    const MSG1: &[u8] = b"one";
    let endpoint2 = endpoint.clone();
    let accept_connection = move |expect_0rtt| {
        let endpoint2 = endpoint2.clone();
        async move {
            let incoming = endpoint2.accept().await.unwrap().accept().unwrap();
            let (connection, established) = incoming.into_0rtt().unwrap_or_else(|_| unreachable!());
            let c = connection.clone();
            tokio::spawn(async move {
                while let Ok(mut x) = c.accept_uni().await {
                    assert_eq!(x.is_0rtt(), expect_0rtt);
                    let msg = x.read_to_end(usize::MAX).await.unwrap();
                    assert_eq!(msg, MSG0);
                }
            });
            // TODO: PQC handshakes seem to break 0-RTT at the moment.
            // Before changes to the feature flags, it seems we never actually
            // tried PQC handshakes in this test. Now we do and break this test.
            // Filed https://github.com/n0-computer/noq/issues/463 to investigate this
            // in the future.
            #[cfg(feature = "__rustls-post-quantum-test")]
            established.await;
            let mut s = connection.open_uni().await.expect("open_uni");
            s.write_all(MSG0).await.expect("write");
            s.finish().unwrap();
            #[cfg(not(feature = "__rustls-post-quantum-test"))]
            established.await;
            info!("sending 1-RTT");
            let mut s = connection.open_uni().await.expect("open_uni");
            s.write_all(MSG1).await.expect("write");
            // The peer might close the connection before ACKing
            let _ = s.finish();
        }
    };

    tokio::spawn(accept_connection(false));

    let connection = endpoint
        .connect(endpoint.local_addr().unwrap(), "localhost")
        .unwrap()
        .into_0rtt()
        .err()
        .expect("0-RTT succeeded without keys")
        .await
        .expect("connect");

    {
        let mut stream = connection.accept_uni().await.expect("incoming streams");
        let msg = stream.read_to_end(usize::MAX).await.expect("read_to_end");
        assert_eq!(msg, MSG0);
        // Read a 1-RTT message to ensure the handshake completes fully, allowing the server's
        // NewSessionTicket frame to be received.
        let mut stream = connection.accept_uni().await.expect("incoming streams");
        let msg = stream.read_to_end(usize::MAX).await.expect("read_to_end");
        assert_eq!(msg, MSG1);
        drop(connection);
    }

    info!("initial connection complete");

    let (connection, zero_rtt) = endpoint
        .connect(endpoint.local_addr().unwrap(), "localhost")
        .unwrap()
        .into_0rtt()
        .unwrap_or_else(|_| panic!("missing 0-RTT keys"));

    // Send something before the handshake can make progress, thereby forcing 0-RTT
    let mut stream_0rtt = connection.open_uni().await.expect("0-RTT open uni");
    info!("sending 0-RTT");
    stream_0rtt.write_all(MSG0).await.expect("0-RTT write");
    stream_0rtt.finish().unwrap();

    tokio::spawn(accept_connection(true));

    // Receive 0.5-RTT
    let mut stream = connection.accept_uni().await.expect("incoming streams");
    let msg = stream.read_to_end(usize::MAX).await.expect("read_to_end");
    assert_eq!(msg, MSG0);
    assert!(zero_rtt.await);

    // Ensure 0-RTT was accepted
    stream_0rtt.stopped().await.expect("0-RTT stopped");

    // Allow the connection to close
    drop((stream_0rtt, stream, connection));

    endpoint.wait_all_draining().await;
}

/// `authenticated()` reports a completed handshake even if the connection has closed since,
/// matching what `Connecting` reports for the same connection.
#[tokio::test]
async fn authenticated_after_close() -> TestResult {
    let _guard = subscribe();
    let endpoint = endpoint();

    let server = {
        let endpoint = endpoint.clone();
        tokio::spawn(async move {
            let conn = endpoint.accept().await.unwrap().await?;
            conn.closed().await;
            Ok::<_, ConnectionError>(conn)
        })
    };

    let client_conn = endpoint
        .connect(endpoint.local_addr()?, "localhost")?
        .await?;
    client_conn.close(0u32.into(), b"done");

    let server_conn = server.await??;
    assert!(matches!(
        server_conn.close_reason(),
        Some(ConnectionError::ApplicationClosed(_))
    ));
    server_conn.authenticated().await?;
    client_conn.authenticated().await?;

    endpoint.wait_all_draining().await;
    Ok(())
}

#[test]
#[cfg_attr(
    any(target_os = "solaris", target_os = "illumos"),
    ignore = "Fails on Solaris and Illumos"
)]
fn echo_v6() {
    run_echo(EchoArgs {
        client_addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        server_addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
        nr_streams: 1,
        stream_size: 10 * 1024,
        receive_window: None,
        stream_receive_window: None,
    });
}

#[test]
#[cfg_attr(target_os = "solaris", ignore = "Sometimes hangs in poll() on Solaris")]
fn echo_v4() {
    run_echo(EchoArgs {
        client_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        nr_streams: 1,
        stream_size: 10 * 1024,
        receive_window: None,
        stream_receive_window: None,
    });
}

#[test]
#[cfg_attr(target_os = "solaris", ignore = "Hangs in poll() on Solaris")]
fn echo_dualstack() {
    run_echo(EchoArgs {
        client_addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        nr_streams: 1,
        stream_size: 10 * 1024,
        receive_window: None,
        stream_receive_window: None,
    });
}

#[test]
#[ignore]
#[cfg_attr(target_os = "solaris", ignore = "Hangs in poll() on Solaris")]
fn stress_receive_window() {
    run_echo(EchoArgs {
        client_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        nr_streams: 50,
        stream_size: 25 * 1024 + 11,
        receive_window: Some(37),
        stream_receive_window: Some(100 * 1024 * 1024),
    });
}

#[test]
#[ignore]
#[cfg_attr(target_os = "solaris", ignore = "Hangs in poll() on Solaris")]
fn stress_stream_receive_window() {
    // Note that there is no point in running this with too many streams,
    // since the window is only active within a stream.
    run_echo(EchoArgs {
        client_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        nr_streams: 2,
        stream_size: 250 * 1024 + 11,
        receive_window: Some(100 * 1024 * 1024),
        stream_receive_window: Some(37),
    });
}

#[test]
#[ignore]
#[cfg_attr(target_os = "solaris", ignore = "Hangs in poll() on Solaris")]
fn stress_both_windows() {
    run_echo(EchoArgs {
        client_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        nr_streams: 50,
        stream_size: 25 * 1024 + 11,
        receive_window: Some(37),
        stream_receive_window: Some(37),
    });
}

fn run_echo(args: EchoArgs) {
    let _guard = subscribe();
    let runtime = rt_basic();
    let handle = {
        // Use small receive windows
        let mut transport_config = TransportConfig::default();
        if let Some(receive_window) = args.receive_window {
            transport_config.receive_window(receive_window.try_into().unwrap());
        }
        if let Some(stream_receive_window) = args.stream_receive_window {
            transport_config.stream_receive_window(stream_receive_window.try_into().unwrap());
        }
        transport_config.max_concurrent_bidi_streams(1_u8.into());
        transport_config.max_concurrent_uni_streams(1_u8.into());
        let transport_config = Arc::new(transport_config);

        // We don't use the `endpoint` helper here because we want two different endpoints with
        // different addresses.
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
        let cert = CertificateDer::from(cert.cert);
        let mut server_config =
            crate::ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();

        server_config.transport = transport_config.clone();
        let server_sock = UdpSocket::bind(args.server_addr).unwrap();
        let server_addr = server_sock.local_addr().unwrap();
        let server = {
            let _guard = runtime.enter();
            let _guard = error_span!("server").entered();
            Endpoint::new(
                Default::default(),
                Some(server_config),
                server_sock,
                Arc::new(TokioRuntime),
            )
            .unwrap()
        };

        let mut roots = RootCertStore::empty();
        roots.add(cert).unwrap();
        let mut client_crypto =
            rustls::ClientConfig::builder_with_provider(default_provider().into())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        client_crypto.key_log = Arc::new(rustls::KeyLogFile::new());

        let client = {
            let _guard = runtime.enter();
            let _guard = error_span!("client").entered();
            Endpoint::client(args.client_addr).unwrap()
        };
        let mut client_config =
            ClientConfig::new(Arc::new(QuicClientConfig::try_from(client_crypto).unwrap()));
        client_config.transport_config(transport_config);
        client.set_default_client_config(client_config);

        let handle = runtime.spawn(async move {
            let incoming = server.accept().await.unwrap();

            // Note for anyone modifying the platform support in this test:
            // If `local_ip` gets available on additional platforms - which
            // requires modifying this test - please update the list of supported
            // platforms in the doc comment of `noq_udp::RecvMeta::dst_ip`.
            if cfg!(target_os = "linux")
                || cfg!(target_os = "android")
                || cfg!(target_os = "freebsd")
                || cfg!(target_os = "openbsd")
                || cfg!(target_os = "netbsd")
                || cfg!(target_os = "macos")
                || (cfg!(target_os = "windows") && !is_wine())
            {
                let local_ip = incoming.local_ip().expect("Local IP must be available");
                assert!(local_ip.is_loopback());
            } else {
                assert_eq!(None, incoming.local_ip());
            }

            let new_conn = incoming.await.unwrap();
            tokio::spawn(async move {
                while let Ok(stream) = new_conn.accept_bi().await {
                    tokio::spawn(echo(stream));
                }
            });
            server.wait_all_draining().await;
        });

        info!("connecting from {} to {}", args.client_addr, server_addr);
        runtime.block_on(
            async move {
                let new_conn = client
                    .connect(server_addr, "localhost")
                    .unwrap()
                    .await
                    .expect("connect");

                /// This is just an arbitrary number to generate deterministic test data
                const SEED: u64 = 0x12345678;

                for i in 0..args.nr_streams {
                    println!("Opening stream {i}");
                    let (mut send, mut recv) = new_conn.open_bi().await.expect("stream open");
                    let msg = gen_data(args.stream_size, SEED);

                    let send_task = async {
                        send.write_all(&msg).await.expect("write");
                        send.finish().unwrap();
                    };
                    let recv_task = async { recv.read_to_end(usize::MAX).await.expect("read") };

                    let (_, data) = tokio::join!(send_task, recv_task);

                    assert_eq!(data[..], msg[..], "Data mismatch");
                }
                new_conn.close(0u32.into(), b"done");
                client.wait_all_draining().await;
            }
            .instrument(error_span!("client")),
        );
        handle
    };
    runtime.block_on(handle).unwrap();
}

struct EchoArgs {
    client_addr: SocketAddr,
    server_addr: SocketAddr,
    nr_streams: usize,
    stream_size: usize,
    receive_window: Option<u64>,
    stream_receive_window: Option<u64>,
}

async fn echo((mut send, mut recv): (SendStream, RecvStream)) {
    loop {
        // These are 32 buffers, for reading approximately 32kB at once
        #[rustfmt::skip]
        let mut bufs = [
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
        ];

        match recv
            .read_many_chunks(&mut bufs)
            .await
            .expect("read bytes many")
        {
            Some(n) => {
                send.write_all_chunks(&mut bufs[..n])
                    .await
                    .expect("write all chunks");
            }
            None => break,
        }
    }

    let _ = send.finish();
}

fn gen_data(size: usize, seed: u64) -> Vec<u8> {
    let mut rng: StdRng = SeedableRng::seed_from_u64(seed);
    let mut buf = vec![0; size];
    rng.fill_bytes(&mut buf);
    buf
}

fn subscribe() -> tracing::subscriber::DefaultGuard {
    let sub = tracing_subscriber::FmtSubscriber::builder()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(|| TestWriter)
        .finish();
    tracing::subscriber::set_default(sub)
}

struct TestWriter;

impl io::Write for TestWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        print!(
            "{}",
            str::from_utf8(buf).expect("tried to log invalid UTF-8")
        );
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        io::stdout().flush()
    }
}

fn rt_basic() -> Runtime {
    Builder::new_current_thread().enable_all().build().unwrap()
}

fn rt_threaded() -> Runtime {
    Builder::new_multi_thread().enable_all().build().unwrap()
}

#[tokio::test]
async fn rebind_recv() {
    let _guard = subscribe();

    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let cert = CertificateDer::from(cert.cert);

    let mut roots = RootCertStore::empty();
    roots.add(cert.clone()).unwrap();

    let client = Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let mut client_config = ClientConfig::with_root_certificates(Arc::new(roots)).unwrap();
    client_config.transport_config(Arc::new({
        let mut cfg = TransportConfig::default();
        cfg.max_concurrent_uni_streams(1u32.into());
        cfg
    }));
    client.set_default_client_config(client_config);

    let server_config =
        crate::ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();
    let server = {
        let _guard = tracing::error_span!("server").entered();
        Endpoint::server(
            server_config,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        )
        .unwrap()
    };
    let server_addr = server.local_addr().unwrap();

    const MSG: &[u8; 5] = b"hello";

    let write_send = Arc::new(tokio::sync::Notify::new());
    let write_recv = write_send.clone();
    let connected_send = Arc::new(tokio::sync::Notify::new());
    let connected_recv = connected_send.clone();
    let server = tokio::spawn(async move {
        let connection = server.accept().await.unwrap().await.unwrap();
        info!("got conn");
        connected_send.notify_one();
        write_recv.notified().await;
        let mut stream = connection.open_uni().await.unwrap();
        stream.write_all(MSG).await.unwrap();
        stream.finish().unwrap();
        // Wait for the stream to be closed, one way or another.
        _ = stream.stopped().await;
    });

    let connection = {
        let _guard = tracing::error_span!("client").entered();
        client
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap()
    };
    info!("connected");
    connected_recv.notified().await;
    client
        .rebind(UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap())
        .unwrap();
    info!("rebound");
    write_send.notify_one();
    let mut stream = connection.accept_uni().await.unwrap();
    assert_eq!(stream.read_to_end(MSG.len()).await.unwrap(), MSG);
    server.await.unwrap();
}

#[tokio::test]
async fn stream_id_flow_control() {
    let _guard = subscribe();
    let mut cfg = TransportConfig::default();
    cfg.max_concurrent_uni_streams(1u32.into());
    let endpoint = endpoint_with_config(cfg);

    let (client, server) = tokio::join!(
        endpoint
            .connect(endpoint.local_addr().unwrap(), "localhost")
            .unwrap(),
        async { endpoint.accept().await.unwrap().await }
    );
    let client = client.unwrap();
    let server = server.unwrap();

    // If `open_uni` doesn't get unblocked when the previous stream is dropped, this will time out.
    tokio::join!(
        async {
            client.open_uni().await.unwrap();
        },
        async {
            client.open_uni().await.unwrap();
        },
        async {
            client.open_uni().await.unwrap();
        },
        async {
            server.accept_uni().await.unwrap();
            server.accept_uni().await.unwrap();
        }
    );
}

#[tokio::test]
async fn two_datagram_readers() {
    let _guard = subscribe();
    let endpoint = endpoint();

    let (client, server) = tokio::join!(
        endpoint
            .connect(endpoint.local_addr().unwrap(), "localhost")
            .unwrap(),
        async { endpoint.accept().await.unwrap().await }
    );
    let client = client.unwrap();
    let server = server.unwrap();

    let done = tokio::sync::Notify::new();
    let (a, b, ()) = tokio::join!(
        async {
            let x = client.read_datagram().await.unwrap();
            done.notify_waiters();
            x
        },
        async {
            let x = client.read_datagram().await.unwrap();
            done.notify_waiters();
            x
        },
        async {
            server.send_datagram(b"one"[..].into()).unwrap();
            done.notified().await;
            server.send_datagram_wait(b"two"[..].into()).await.unwrap();
        }
    );
    assert!(*a == *b"one" || *b == *b"one");
    assert!(*a == *b"two" || *b == *b"two");
}

#[tokio::test]
async fn multiple_conns_with_zero_length_cids() {
    let _guard = subscribe();
    let mut factory = EndpointFactory::new();
    factory
        .endpoint_config
        .cid_generator(Arc::new(|| Box::new(RandomConnectionIdGenerator::new(0))));
    let server = factory.endpoint("server");
    let server_addr = server.local_addr().unwrap();

    let client1 = factory.endpoint("client1");
    let client2 = factory.endpoint("client2");

    let client1 = async move {
        let conn = client1
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        conn.closed().await;
    }
    .instrument(error_span!("client1"));
    let client2 = async move {
        let conn = client2
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        conn.closed().await;
    }
    .instrument(error_span!("client2"));
    let server = async move {
        let client1 = server.accept().await.unwrap().await.unwrap();
        let client2 = server.accept().await.unwrap().await.unwrap();
        // Both connections are now concurrently live.
        client1.close(42u32.into(), &[]);
        client2.close(42u32.into(), &[]);
    }
    .instrument(error_span!("server"));
    tokio::join!(client1, client2, server);
}

#[tokio::test]
async fn stream_stopped() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = { factory.endpoint("server") };
    let server_addr = server.local_addr().unwrap();

    let client = { factory.endpoint("client1") };

    let client = async move {
        let conn = client
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        let mut stream = conn.open_uni().await.unwrap();
        let stopped1 = stream.stopped();
        let stopped2 = stream.stopped();
        let stopped3 = stream.stopped();

        stream.write_all(b"hi").await.unwrap();
        // spawn one of the futures into a task
        let stopped1 = tokio::task::spawn(stopped1);
        // verify that both futures resolved
        let (stopped1, stopped2) = tokio::join!(stopped1, stopped2);
        assert!(matches!(stopped1, Ok(Ok(Some(val))) if val == 42u32.into()));
        assert!(matches!(stopped2, Ok(Some(val)) if val == 42u32.into()));
        // drop the stream
        drop(stream);
        // verify that a future also resolves after dropping the stream
        let stopped3 = stopped3.await;
        assert_eq!(stopped3, Ok(Some(42u32.into())));
    };
    let client =
        tokio::time::timeout(Duration::from_millis(100), client).instrument(error_span!("client"));
    let server = async move {
        let conn = server.accept().await.unwrap().await.unwrap();
        let mut stream = conn.accept_uni().await.unwrap();
        let mut buf = [0u8; 2];
        stream.read_exact(&mut buf).await.unwrap();
        stream.stop(42u32.into()).unwrap();
        conn
    }
    .instrument(error_span!("server"));
    let (client, conn) = tokio::join!(client, server);
    client.expect("timeout");
    drop(conn);
}

#[tokio::test]
async fn stream_stopped_2() {
    let _guard = subscribe();
    let endpoint = endpoint();

    let (conn, _server_conn) = tokio::try_join!(
        endpoint
            .connect(endpoint.local_addr().unwrap(), "localhost")
            .unwrap(),
        async { endpoint.accept().await.unwrap().await }
    )
    .unwrap();
    let send_stream = conn.open_uni().await.unwrap();
    let stopped = tokio::time::timeout(Duration::from_millis(100), send_stream.stopped())
        .instrument(error_span!("stopped"));
    tokio::pin!(stopped);
    // poll the future once so that the waker is registered.
    tokio::select! {
        biased;
        _x = &mut stopped => {},
        _x = std::future::ready(()) => {}
    }
    // drop the send stream
    drop(send_stream);
    // make sure the stopped future still resolves
    let res = stopped.await;
    assert_eq!(res, Ok(Ok(None)));
}

#[tokio::test]
async fn test_multipath_negotiated() {
    let _logging = subscribe();
    let factory = EndpointFactory::new();

    let mut transport_config = TransportConfig::default();
    transport_config.max_concurrent_multipath_paths(1);
    let server = factory.endpoint_with_config("server", transport_config);
    let server_addr = server.local_addr().unwrap();

    let server_task = async move {
        let conn = server.accept().await.unwrap().await.unwrap();
        conn.closed().await;
    }
    .instrument(info_span!("server"));

    let mut transport_config = TransportConfig::default();
    transport_config.max_concurrent_multipath_paths(1);
    let client = factory.endpoint_with_config("client", transport_config);

    let client_task = async move {
        let conn = client
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        assert!(conn.is_multipath_enabled());
    }
    .instrument(info_span!("client"));

    tokio::join!(server_task, client_task);
}

#[tokio::test]
async fn test_open_path_ensure_existing_path() {
    let _logging = subscribe();
    let factory = EndpointFactory::new();

    let mut transport_config = TransportConfig::default();
    transport_config.max_concurrent_multipath_paths(1);
    let server = factory.endpoint_with_config("server", transport_config);
    let server_addr = server.local_addr().unwrap();

    let server_task = async move {
        let conn = server.accept().await.unwrap().await.unwrap();
        conn.closed().await;
    }
    .instrument(info_span!("server"));

    let mut transport_config = TransportConfig::default();
    transport_config.max_concurrent_multipath_paths(1);
    let client = factory.endpoint_with_config("client", transport_config);

    let client_task = async move {
        let conn = client
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();

        // Re-ensuring the already-established path (PathId::ZERO) takes the
        // `existed` branch in `open_path_ensure`.
        let fut = conn.open_path_ensure(FourTuple::from_remote(server_addr), PathStatus::Available);
        let expected_path_id = fut
            .path_id()
            .expect("open_path_ensure should allocate or reuse a path id");

        let path = tokio::time::timeout(Duration::from_millis(200), fut)
            .await
            .expect("open_path_ensure(existing path) timed out")
            .expect("open_path_ensure(existing path) failed");
        assert_eq!(path.id(), expected_path_id);
        assert_eq!(path.remote_address().unwrap(), server_addr);
    }
    .instrument(info_span!("client"));

    tokio::join!(server_task, client_task);
}

#[tokio::test]
async fn test_multipath_observed_address() {
    let _logging = subscribe();
    let factory = EndpointFactory::new();

    let mut transport_config = TransportConfig::default();
    transport_config.max_concurrent_multipath_paths(2);
    transport_config.send_observed_address_reports(true);
    transport_config.receive_observed_address_reports(true);
    let server = factory.endpoint_with_config("server", transport_config);
    let server_addr = server.local_addr().unwrap();

    let server_task = async move {
        let conn = server.accept().await.unwrap().await.unwrap();
        conn.closed().await;
    }
    .instrument(info_span!("server"));

    let mut transport_config = TransportConfig::default();
    transport_config.max_concurrent_multipath_paths(2);
    transport_config.send_observed_address_reports(true);
    transport_config.receive_observed_address_reports(true);

    let client = factory.endpoint_with_config("client", transport_config);

    let client_task = async move {
        let conn = client
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        // small synchronization step necessary to allow the server to set remote CIDs
        // TODO(@divma): this is not fixed by removing the early check of remote CIDs, at least not
        // right now. Removing the check makes poll_transmit panic somewhere. So, eval removing
        // this sleep after the poll_transmit unwraps have been addressed
        tokio::time::sleep(Duration::from_millis(200)).await;
        let path = conn
            .open_path(FourTuple::from_remote(server_addr), PathStatus::Available)
            .await
            .unwrap();
        let mut reports = path.observed_external_addr().unwrap();
        let observed = reports.next().await.unwrap();

        // in this instance the test is local and the locally known and remotely observed addresses
        // should coincide
        assert_eq!(observed, client.local_addr().unwrap());
    }
    .instrument(info_span!("client"));

    tokio::join!(server_task, client_task);
}

#[tokio::test]
async fn on_closed() {
    let _guard = subscribe();
    let endpoint = endpoint();
    let endpoint2 = endpoint.clone();
    let server_task = tokio::spawn(async move {
        let conn = endpoint2
            .accept()
            .await
            .expect("endpoint")
            .await
            .expect("connection");
        let on_closed = conn.on_closed();
        let cause = conn.closed().await;
        let closed = on_closed.await;
        assert!(matches!(cause, ConnectionError::ApplicationClosed(_)));
        assert!(matches!(
            closed.reason,
            ConnectionError::ApplicationClosed(_)
        ));
    });
    let client_task = tokio::spawn(async move {
        let conn = endpoint
            .connect(endpoint.local_addr().unwrap(), "localhost")
            .unwrap()
            .await
            .expect("connect");
        let on_closed1 = conn.on_closed();
        let on_closed2 = conn.on_closed();
        drop(conn);

        assert_eq!(on_closed1.await.reason, ConnectionError::LocallyClosed);
        assert_eq!(on_closed2.await.reason, ConnectionError::LocallyClosed);
    });
    let (server_res, client_res) = tokio::join!(server_task, client_task);
    server_res.expect("server task panicked");
    client_res.expect("client task panicked");
}

#[tokio::test]
async fn on_closed_endpoint_drop() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let client = factory.endpoint("client");
    let server = factory.endpoint("server");
    let server_addr = server.local_addr().unwrap();
    let server_task = tokio::time::timeout(
        Duration::from_millis(500),
        tokio::spawn(async move {
            let conn = server
                .accept()
                .await
                .expect("endpoint")
                .await
                .expect("accept");
            println!("accepted");
            let on_closed = conn.on_closed();
            drop(conn);
            drop(server);
            let closed = on_closed.await;
            // Depending on timing we might have received a close frame or not.
            assert!(matches!(
                closed.reason,
                ConnectionError::ApplicationClosed(_) | ConnectionError::LocallyClosed
            ));
        }),
    );
    let client_task = tokio::time::timeout(
        Duration::from_millis(500),
        tokio::spawn(async move {
            let conn = client
                .connect(server_addr, "localhost")
                .unwrap()
                .await
                .expect("connect");
            println!("connected");
            let on_closed = conn.on_closed();
            drop(conn);
            drop(client);
            let closed = on_closed.await;
            // Depending on timing we might have received a close frame or not.
            assert!(matches!(
                closed.reason,
                ConnectionError::ApplicationClosed(_) | ConnectionError::LocallyClosed
            ));
        }),
    );
    let (server_res, client_res) = tokio::join!(server_task, client_task);
    server_res
        .expect("server timeout")
        .expect("server task panicked");
    client_res
        .expect("client timeout")
        .expect("client task panicked");
}

#[tokio::test]
async fn weak_connection_handle() {
    let _guard = subscribe();
    let endpoint = endpoint();
    let endpoint2 = endpoint.clone();
    let server_task = tokio::spawn(async move {
        let conn = endpoint2
            .accept()
            .await
            .expect("endpoint")
            .await
            .expect("connection");
        // create a weak handle to the connection
        // ensure the underlying connection is not immediately dropped
        let weak = conn.weak_handle();
        assert!(weak.is_alive());
        drop(conn);
        // wait to ensure the connection is fully cleaned up
        endpoint2.wait_idle().await;
        assert!(!weak.is_alive());
    });
    let client_task = tokio::spawn(async move {
        let conn = endpoint
            .connect(endpoint.local_addr().unwrap(), "localhost")
            .unwrap()
            .await
            .expect("connect");
        conn.on_closed().await;
    });
    let (server_res, client_res) = tokio::join!(server_task, client_task);
    server_res.expect("server task panicked");
    client_res.expect("client task panicked");
}

#[tokio::test(start_paused = true)]
async fn dropped_endpoint_cleans_up() {
    let _guard = subscribe();

    let mut endpoint_factory = EndpointFactory::new();
    let cid_generator = Arc::new(|| -> Box<dyn proto::ConnectionIdGenerator> {
        Box::<proto::HashedConnectionIdGenerator>::default()
    });
    endpoint_factory
        .endpoint_config
        .cid_generator(cid_generator.clone());
    let endpoint = endpoint_factory.endpoint("endpoint");
    drop(endpoint_factory);
    assert_eq!(Arc::strong_count(&cid_generator), 2);
    drop(endpoint);
    // Let the driver task run; paused runtimes are guaranteed to drain pending work on sleep.
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(Arc::strong_count(&cid_generator), 1);
}

#[tokio::test]
async fn dropped_connection_cleans_up() {
    let _guard = subscribe();
    let endpoint = endpoint();
    tokio::join!(
        async {
            endpoint
                .connect(endpoint.local_addr().unwrap(), "localhost")
                .unwrap()
                .await
                .unwrap()
        },
        async { endpoint.accept().await.unwrap().await.unwrap() }
    );
    endpoint.wait_all_draining().await;
}

/// Test that accessing stats from `Path` works as expected.
#[tokio::test]
async fn path_clone_stats_after_abandon() {
    let _logging = subscribe();
    let factory = EndpointFactory::new();

    // Set up multipath endpoints
    let mut transport_config = TransportConfig::default();
    transport_config.max_concurrent_multipath_paths(2);
    let server = factory.endpoint_with_config("server", transport_config);
    let server_addr = server.local_addr().unwrap();

    let server_task = async move {
        let conn = server.accept().await.unwrap().await.unwrap();
        conn.closed().await;
    }
    .instrument(info_span!("server"));

    let mut transport_config = TransportConfig::default();
    transport_config.max_concurrent_multipath_paths(2);
    let client = factory.endpoint_with_config("client", transport_config);

    let client_task = async move {
        let conn = client
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();

        // Open a second path, while giving the remote some time to issue cids.
        let path = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match conn
                    .open_path(FourTuple::from_remote(server_addr), PathStatus::Available)
                    .await
                {
                    Ok(path) => break path,
                    Err(proto::PathError::RemoteCidsExhausted) => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    Err(err) => panic!("Unexpected path error: {err:#}"),
                }
            }
        })
        .await
        .expect("timeout");
        let path_id = path.id();

        // Subscribe to path events before doing anything
        let mut path_events = conn.path_events();

        // Create a clone to further check our refcounting, and drop the original `Path`
        let path_clone = path.clone();
        drop(path);

        // Close the path to trigger abandonment
        let _ = path_clone.close();

        // Wait for the Abandoned event
        while let Some(Ok(evt)) = path_events.next().await {
            if let proto::PathEvent::Discarded { id, .. } = evt
                && id == path_id
            {
                break;
            }
        }

        // Now try to get stats from the cloned path and ensure this doesn't panic.
        let _stats = path_clone.stats();

        // Also create a weak handle and again check that stats are available.
        let weak_path = path_clone.weak_handle();
        let _stats = weak_path.upgrade().unwrap().stats();

        // This still works after the conn is dropped.
        drop(conn);
        let _stats = path_clone.stats();
        // Upgrading the weak path still succeeds because we still have a `Path`,
        // which keeps the conn alive.
        let _stats = weak_path.upgrade().unwrap().stats();

        // After dropping the path, upgrading fails after the endpoint cleared the connection.
        drop(path_clone);
        client.wait_idle().await;
        assert!(weak_path.upgrade().is_none());
    }
    .instrument(info_span!("client"));

    tokio::join!(server_task, client_task);
}

/// `Closed::path_stats` should expose stats for every path the connection
/// knew about — paths still in the proto layer at close time and paths
/// already discarded but cached in the noq layer's final stats.
#[tokio::test]
async fn closed_includes_path_stats_for_all_known_paths() -> TestResult {
    let _logging = subscribe();
    let factory = EndpointFactory::new();

    let mut transport_config = TransportConfig::default();
    transport_config.max_concurrent_multipath_paths(3);
    let server = factory.endpoint_with_config("server", transport_config.clone());
    let server_addr = server.local_addr()?;

    let server_task = async move {
        let conn = server.accept().await.ok_or("closed conn?")?.await?;
        let _ = conn.closed().await;
        TestResult::Ok(())
    }
    .instrument(info_span!("server"));

    let client = factory.endpoint_with_config("client", transport_config);

    let client_task = async move {
        let conn = client.connect(server_addr, "localhost")?.await?;
        let mut path_events = conn.path_events();

        // Open a second path.
        let path2 = loop {
            match conn
                .open_path(FourTuple::from_remote(server_addr), PathStatus::Available)
                .await
            {
                Ok(p) => break p,
                Err(proto::PathError::RemoteCidsExhausted) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(err) => Err(err)?,
            }
        };
        let path2_id = path2.id();

        // Close path 2 and wait for the Discarded event. We hold `path2`
        // alive past the discard so the final stats land in noq's
        // `final_path_stats` cache and become visible in `Closed`.
        path2.close()?;
        while let Some(Ok(evt)) = path_events.next().await {
            if let proto::PathEvent::Discarded { id, .. } = evt
                && id == path2_id
            {
                break;
            }
        }

        // Now close the connection. The initial path should still be in
        // proto.paths() at close time.
        let on_closed_fut = conn.on_closed();
        conn.close(0u32.into(), b"done");
        let closed = on_closed_fut.await;

        let initial_path = PathId::ZERO;
        let ids: Vec<_> = closed.path_stats.iter().map(|(id, _stats)| *id).collect();
        assert!(
            closed.path_stats.iter().any(|(id, _stats)| *id == path2_id),
            "Closed.path_stats missing the discarded path {path2_id:?}; ids={ids:?}",
        );
        assert!(
            closed
                .path_stats
                .iter()
                .any(|(id, _stats)| *id == initial_path),
            "Closed.path_stats missing the initial path {initial_path:?}; ids={ids:?}",
        );

        TestResult::Ok(())
    }
    .instrument(info_span!("client"));

    let (server_res, client_res) = tokio::join!(server_task, client_task);
    server_res?;
    client_res?;
    Ok(())
}

/// Tests the [`Path::close`] api.
///
/// It should:
/// - Immediately finish for the local endpoint.
/// - Return an error if called more than once.
/// - Events should reflect the path abandon.
#[tokio::test]
async fn close_path() -> TestResult {
    let _logging = subscribe();
    let factory = EndpointFactory::new();

    let mut transport_config = TransportConfig::default();
    transport_config.max_concurrent_multipath_paths(2);
    let server = factory.endpoint_with_config("server", transport_config);
    let server_addr = server.local_addr()?;

    let (test_done_tx, test_done_rx) = tokio::sync::oneshot::channel();

    let server_task = async move {
        let conn = server.accept().await.ok_or("closed conn?")?.await?;
        let mut path_events = conn.path_events();

        // The server learns the path ID from the Opened event
        let mut path_id = None;
        while let Some(Ok(evt)) = path_events.next().await {
            if let proto::PathEvent::Established { id, .. } = evt {
                path_id = Some(id);
                break;
            }
        }
        let path_id = path_id.expect("path_events closed before Opened event");

        // Wait for the server to see the Abandoned event for the same path
        while let Some(Ok(evt)) = path_events.next().await {
            if let proto::PathEvent::Discarded { id, .. } = evt
                && id == path_id
            {
                break;
            }
        }

        test_done_tx.send(()).expect("not dropped");

        server.wait_all_draining().await;

        TestResult::Ok(())
    }
    .instrument(info_span!("server"));

    let mut transport_config = TransportConfig::default();
    transport_config.max_concurrent_multipath_paths(2);
    let client = factory.endpoint_with_config("client", transport_config);

    let client_task = async move {
        let conn = client.connect(server_addr, "localhost")?.await?;
        let mut path_events = conn.path_events();

        // Open a second path, retrying until remote CIDs are available
        let path = loop {
            match conn
                .open_path(FourTuple::from_remote(server_addr), PathStatus::Available)
                .await
            {
                Ok(path) => break path,
                Err(proto::PathError::RemoteCidsExhausted) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(err) => Err(err)?,
            }
        };
        let path_id = path.id();

        // First close succeeds
        path.close()?;
        // Second close returns ClosedPath error
        assert_eq!(path.close(), Err(proto::ClosePathError::ClosedPath));

        // Wait for the client to see its own Abandoned event
        while let Some(Ok(evt)) = path_events.next().await {
            if let proto::PathEvent::Discarded { id, .. } = evt
                && id == path_id
            {
                break;
            }
        }

        test_done_rx.await.expect("not dropped");

        client.close(0u8.into(), b"test finished");
        client.wait_all_draining().await;

        TestResult::Ok(())
    }
    .instrument(info_span!("client"));

    let (server_res, client_res) = tokio::join!(server_task, client_task);
    server_res?;
    client_res?;
    Ok(())
}

/// After `initiate_nat_traversal_round`, the connection driver should be
/// woken so that the REACH_OUT frame is sent promptly. Without a wake,
/// the frame sits pending until a timer or application data triggers
/// packet assembly, causing multi-second delays in NAT traversal.
///
/// This test connects two endpoints, initiates NAT traversal on an idle
/// connection, then checks that the server's `get_remote_nat_traversal_addresses`
/// returns the client's address within 500ms — proving the REACH_OUT frame
/// was sent and processed promptly.
///
/// Note: `get_remote_nat_traversal_addresses` returns addresses learned
/// via ADD_ADDRESS frames, not REACH_OUT. So we instead check that the
/// ADD_ADDRESS from `add_nat_traversal_address` is delivered promptly
/// (which also requires wake).
#[tokio::test]
async fn nat_traversal_wakes_connection_driver() -> TestResult {
    let _logging = subscribe();
    let factory = EndpointFactory::new();

    let mut transport_config = TransportConfig::default();
    transport_config.max_concurrent_multipath_paths(3);
    transport_config.max_remote_nat_traversal_addresses(10);
    let server = factory.endpoint_with_config("server", transport_config.clone());
    let server_addr = server.local_addr().unwrap();

    let client = factory.endpoint_with_config("client", transport_config);
    let (server_conn_tx, server_conn_rx) = tokio::sync::oneshot::channel();

    let server_task = async move {
        let conn = server.accept().await.unwrap().await.unwrap();
        server_conn_tx.send(conn.clone()).unwrap();
        conn.closed().await;
    }
    .instrument(info_span!("server"));

    let client_task = async move {
        let conn = client
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();

        let server_conn = server_conn_rx.await.unwrap();

        // Wait for the connection to become idle (handshake done, no app data)
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Server adds its address — this queues an ADD_ADDRESS frame.
        // Without wake(), this frame won't be sent until a timer fires.
        server_conn.add_nat_traversal_address(server_addr).unwrap();

        // The client should learn the server's address within 500ms.
        let result = tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                if let Ok(addrs) = conn.get_remote_nat_traversal_addresses()
                    && addrs.contains(&server_addr)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            result.is_ok(),
            "Client should learn server's address (via ADD_ADDRESS) within 500ms — \
             frame likely stuck waiting for connection driver wake"
        );

        conn.close(0u8.into(), b"done");
    }
    .instrument(info_span!("client"));

    tokio::join!(server_task, client_task);
    Ok(())
}

/// After switching from `StreamAffinity::Block` to any other `StreamAffinity`,
/// the connection driver should be woken so that any buffered STREAM data is sent.
/// Without a wake, the data sits pending until something else triggers packet
/// assembly.
///
/// This test connects two endpoints and opens a uni stream with its affinity set
/// to `StreamAffinity::Block`, writes and finishes it, and checks the server does
/// not see the stream while the connection goes idle. It then unblocks the stream
/// and checks that the server reads all of its data within 10s.
#[tokio::test(start_paused = true)]
async fn stream_affinity_wakes_connection_driver() -> TestResult {
    let _logging = subscribe();
    let factory = EndpointFactory::new();

    let server = factory.endpoint("server");
    let server_addr = server.local_addr().unwrap();

    let client = factory.endpoint("client");
    let (server_conn_tx, server_conn_rx) = tokio::sync::oneshot::channel();

    let server_task = async move {
        let conn = server.accept().await.unwrap().await.unwrap();
        server_conn_tx.send(conn.clone()).unwrap();
        conn.closed().await;
    }
    .instrument(info_span!("server"));

    let client_task = async move {
        let conn = client
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();

        let server_conn = server_conn_rx.await.unwrap();

        // Buffer the stream's data and FIN while it is blocked, nothing is actually sent b/c the
        // stream is blocked.
        const MSG: &[u8] = b"blocked until woken";
        let mut send = conn.open_uni().await.unwrap();
        send.set_affinity(StreamAffinity::Block).unwrap();
        send.write_all(MSG).await.unwrap();
        send.finish().unwrap();

        // Wait for the connection to become idle.
        // The server should not see the blocked stream yet.
        let accepted =
            tokio::time::timeout(Duration::from_millis(100), server_conn.accept_uni()).await;
        assert!(
            accepted.is_err(),
            "server should not see a stream whose affinity is Block"
        );

        // Unblocking requeues the stream's data.
        send.set_affinity(StreamAffinity::Any).unwrap();

        // The server should read the whole stream within 10s.
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            let mut recv = server_conn.accept_uni().await.unwrap();
            recv.read_to_end(usize::MAX).await.unwrap()
        })
        .await;
        let Ok(received) = result else {
            panic!(
                "server should read the unblocked stream within 10s — \
                 data likely stuck waiting for connection driver wake"
            );
        };
        assert_eq!(received, MSG);

        conn.close(0u8.into(), b"done");
    }
    .instrument(info_span!("client"));

    tokio::join!(server_task, client_task);
    Ok(())
}

/// A stream with `StreamAffinity::Sticky` sends its STREAM frames only on the pinned path.
///
/// Both paths are available, so it is the affinity and not the path status that decides
/// which path carries the data.
///
/// The test sends one stream pinned to the first path, then one pinned to the second path.
/// This is to ensure that the data was not sent on the first path as a fluke.
#[tokio::test(start_paused = true)]
async fn stream_affinity_pins_stream_to_path() -> TestResult {
    let _logging = subscribe();
    let factory = EndpointFactory::new();

    let mut transport_config = TransportConfig::default();
    transport_config.max_concurrent_multipath_paths(2);
    let server = factory.endpoint_with_config("server", transport_config.clone());
    let server_addr = server.local_addr().unwrap();

    let client = factory.endpoint_with_config("client", transport_config);
    let (server_conn_tx, server_conn_rx) = tokio::sync::oneshot::channel();

    let server_task = async move {
        let conn = server.accept().await.unwrap().await.unwrap();
        server_conn_tx.send(conn.clone()).unwrap();
        conn.closed().await;
    }
    .instrument(info_span!("server"));

    let client_task = async move {
        let conn = client
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();

        let server_conn = server_conn_rx.await.unwrap();

        // Open a second path, retrying until remote CIDs are available
        let path = loop {
            match conn
                .open_path(FourTuple::from_remote(server_addr), PathStatus::Available)
                .await
            {
                Ok(path) => break path,
                Err(proto::PathError::RemoteCidsExhausted) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(err) => panic!("Unexpected path error: {err:#}"),
            }
        };
        let first = PathId::ZERO;
        let second = path.id();
        const MSG: &[u8] = b"stream affinity";

        // Pin a stream to the first path.
        let first_before = conn.path_stats(first).unwrap().frame_tx.stream;
        let second_before = conn.path_stats(second).unwrap().frame_tx.stream;

        let mut send = conn.open_uni().await.unwrap();
        send.set_affinity(StreamAffinity::Sticky(first)).unwrap();
        send.write_all(MSG).await.unwrap();
        send.finish().unwrap();

        let received = tokio::time::timeout(Duration::from_secs(10), async {
            let mut recv = server_conn.accept_uni().await.unwrap();
            recv.read_to_end(usize::MAX).await.unwrap()
        })
        .await
        .expect("server should read the stream pinned to the first path within 10s");
        assert_eq!(received, MSG);

        // Retransmits may add STREAM frames, but only on the pinned path.
        assert!(
            conn.path_stats(first).unwrap().frame_tx.stream > first_before,
            "stream should use path {first}"
        );
        assert_eq!(
            conn.path_stats(second).unwrap().frame_tx.stream,
            second_before,
            "stream should not use path {second}"
        );

        // Pin a new stream to the second path.
        // If affinity were ignored and the data just went to whichever path the scheduler prefers,
        // either this check or the one above would fail.
        let first_before = conn.path_stats(first).unwrap().frame_tx.stream;
        let second_before = conn.path_stats(second).unwrap().frame_tx.stream;

        let mut send = conn.open_uni().await.unwrap();
        send.set_affinity(StreamAffinity::Sticky(second)).unwrap();
        send.write_all(MSG).await.unwrap();
        send.finish().unwrap();

        let received = tokio::time::timeout(Duration::from_secs(10), async {
            let mut recv = server_conn.accept_uni().await.unwrap();
            recv.read_to_end(usize::MAX).await.unwrap()
        })
        .await
        .expect("server should read the stream pinned to the second path within 10s");
        assert_eq!(received, MSG);

        assert!(
            conn.path_stats(second).unwrap().frame_tx.stream > second_before,
            "stream should use path {second}"
        );
        assert_eq!(
            conn.path_stats(first).unwrap().frame_tx.stream,
            first_before,
            "stream should not use path {first}"
        );

        conn.close(0u8.into(), b"done");
    }
    .instrument(info_span!("client"));

    tokio::join!(server_task, client_task);
    Ok(())
}

#[tokio::test]
async fn stream_drop_removes_blocked_reader() {
    let _guard = subscribe();

    for drop_stream in [false, true] {
        let endpoint_factory = EndpointFactory::new();
        let server = endpoint_factory.endpoint("server");
        let server_address = server.local_addr().unwrap();
        let client = endpoint_factory.endpoint("client");

        let server_task = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let mut stream = conn.accept_uni().await.unwrap();

            // read "hello"
            let mut buf = [0u8; 5];
            stream.read_exact(&mut buf).await.unwrap();

            let (waker, wake_counter) = new_count_waker();
            let mut cx = Context::from_waker(&waker);
            // do a blocking read which will add the stream in conn.blocked_readers
            {
                let mut buf = [0u8; 64];
                let read_fut = stream.read(&mut buf);
                tokio::pin!(read_fut);
                assert!(matches!(read_fut.as_mut().poll(&mut cx), Poll::Pending));
            }

            if !drop_stream {
                assert_eq!(wake_counter.wakes(), 0);
                // We have a blocked reader, closing the connection should wake it. We use this as
                // a proxy to assert that the stream is in conn.blocked_readers.
                conn.close(0u32.into(), b"done");
                assert_eq!(wake_counter.wakes(), 1);
            } else {
                // dropping the stream should remove it from conn.blocked_readers, so we don't
                // expect any wakeups
                drop(stream);
                assert_eq!(wake_counter.wakes(), 0, "no wakeups should have occurred");
                conn.close(0u32.into(), b"done");
                assert_eq!(wake_counter.wakes(), 0, "no wakeups should have occurred");
            }
        });

        let conn = client
            .connect(server_address, "localhost")
            .unwrap()
            .await
            .unwrap();
        let mut stream = conn.open_uni().await.unwrap();
        // need to send some data to actually start the stream
        stream.write_all(b"hello").await.unwrap();

        server_task.await.unwrap();
    }
}

/// Test that dropping a `RecvStream` after cancelling a read and then
/// explicitly `stop`ing it doesn't panic.
#[tokio::test]
async fn recv_stream_cancel_stop_drop() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = factory.endpoint("server");
    let server_addr = server.local_addr().unwrap();
    let client = factory.endpoint("client");
    let recv_dropped = tokio::sync::SetOnce::new();
    tokio::join!(
        async {
            let conn = server.accept().await.unwrap().await.unwrap();
            let mut recv = conn.accept_uni().await.unwrap();
            // Create a future to read from the stream, poll it once, then immediately drop it
            {
                let fut = pin!(recv.read_to_end(usize::MAX));
                let mut cx = Context::from_waker(Waker::noop());
                assert!(fut.poll(&mut cx).is_pending());
            }
            recv_dropped.set(()).unwrap();
            recv.stop(0u32.into()).unwrap();
        },
        async {
            let conn = client
                .connect(server_addr, "localhost")
                .unwrap()
                .await
                .unwrap();
            let mut send = conn.open_uni().await.unwrap();
            _ = send.write_all(b"hello").await;
            // Don't drop (finish) the send stream until the read has been
            // cancelled by the server, ensuring that read_to_end can't complete
            // immediately.
            recv_dropped.wait().await;
        },
    );
}

/// Dropping a pending `read_to_end` future makes subsequent reads fail because `read_to_end` uses
/// the unordered API internally.
#[tokio::test]
async fn recv_stream_cancel_read_to_end_then_ordered_read_is_closed() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = factory.endpoint("server");
    let server_addr = server.local_addr().unwrap();
    let client = factory.endpoint("client");
    let ordered_read_done = tokio::sync::SetOnce::new();

    tokio::join!(
        async {
            let conn = server.accept().await.unwrap().await.unwrap();
            let mut recv = conn.accept_uni().await.unwrap();
            {
                let fut = pin!(recv.read_to_end(usize::MAX));
                let mut cx = Context::from_waker(Waker::noop());
                assert!(fut.poll(&mut cx).is_pending());
            }

            {
                let mut buf = [0; 1];
                let fut = pin!(recv.read(&mut buf));
                let mut cx = Context::from_waker(Waker::noop());
                assert!(matches!(
                    fut.poll(&mut cx),
                    Poll::Ready(Err(crate::ReadError::ClosedStream))
                ));
            }
            assert_eq!(
                recv.read_to_end(usize::MAX).await,
                Err(crate::ReadToEndError::Read(crate::ReadError::ClosedStream))
            );
            ordered_read_done.set(()).unwrap();
        },
        async {
            let conn = client
                .connect(server_addr, "localhost")
                .unwrap()
                .await
                .unwrap();
            let mut send = conn.open_uni().await.unwrap();
            send.write_all(b"hello").await.unwrap();
            ordered_read_done.wait().await;
        },
    );
}

#[tokio::test]
async fn read_to_end_limit_covers_data_read_out_of_order() {
    let _guard = subscribe();
    const BLOCK: [u8; 800] = [42; 800];
    let factory = EndpointFactory::new();
    let server = factory.endpoint("server");
    let server_addr = server.local_addr().unwrap();
    let mut transport_config = TransportConfig::default();
    transport_config.mtu_discovery_config(None);
    let client = factory.endpoint_with_config("client", transport_config);
    let client_addr = client.local_addr().unwrap();

    let proxy = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let is_holding = Arc::new(AtomicBool::new(false));
    let blocks_seen = Arc::new(AtomicUsize::new(0));
    tokio::spawn({
        let is_holding = is_holding.clone();
        let blocks_seen = blocks_seen.clone();
        async move {
            let mut buf = [0; 2048];
            loop {
                let (len, from) = proxy.recv_from(&mut buf).await.unwrap();
                let to = if from == client_addr {
                    server_addr
                } else {
                    client_addr
                };
                if from == client_addr
                    && len > BLOCK.len()
                    && is_holding.load(Ordering::Relaxed)
                    && blocks_seen.fetch_add(1, Ordering::Relaxed) != 1
                {
                    continue;
                }
                proxy.send_to(&buf[..len], to).await.unwrap();
            }
        }
    });

    let (conn, server_conn) = tokio::join!(
        async {
            client
                .connect(proxy_addr, "localhost")
                .unwrap()
                .await
                .unwrap()
        },
        async { server.accept().await.unwrap().await.unwrap() },
    );
    let mut send = conn.open_uni().await.unwrap();
    is_holding.store(true, Ordering::Relaxed);
    send.write_all(&BLOCK).await.unwrap();
    while blocks_seen.load(Ordering::Relaxed) == 0 {
        tokio::task::yield_now().await;
    }
    send.write_all(&BLOCK).await.unwrap();
    send.finish().unwrap();

    let mut recv = server_conn.accept_uni().await.unwrap();
    let mut fut = pin!(recv.read_to_end(BLOCK.len()));
    let first_poll = fut.as_mut().poll(&mut Context::from_waker(Waker::noop()));
    is_holding.store(false, Ordering::Relaxed);

    let res = match first_poll {
        Poll::Ready(res) => res,
        Poll::Pending => tokio::time::timeout(Duration::from_secs(10), fut)
            .await
            .unwrap(),
    };
    assert_eq!(
        res.map(|data| data.len()),
        Err(crate::ReadToEndError::TooLong)
    );
}

/// Regression test for an `active_connections` underflow panic in the endpoint driver.
///
/// `ConnectionSet::insert` used to only increment `active_connections` when the endpoint
/// isn't already closed, but `State::handle_events` decremented it unconditionally when a
/// connection reports that it started draining. Accepting an `Incoming` *after*
/// `Endpoint::close` therefore inserted a connection that is never counted, yet still
/// drains and emits a `Draining` endpoint event, causing `active_connections -= 1` to
/// underflow.
///
/// This was fixed by removing the guard checking if the endpoint was closed in
/// `Incoming::accept`.
#[tokio::test(start_paused = true)]
async fn regression_incoming_accept_after_endpoint_close_panic() -> TestResult {
    let _guard = subscribe();

    let factory = EndpointFactory::new();
    let runtime = Arc::new(PanicPropagatingRuntime::new());

    let endpoint = factory.endpoint_with_runtime("ep", TransportConfig::default(), runtime.clone());
    let addr = endpoint.local_addr()?;

    // self-connect, but immediately close the client side, to ensure it doesn't linger
    drop(endpoint.connect(addr, "localhost")?);
    let incoming = endpoint.accept().await.unwrap();

    endpoint.close(0u32.into(), b"");

    drop(incoming.accept()?);
    drop(endpoint); // closes the endpoint

    // advance the time to allow for draining connections (we can be generous due to simulated time)
    tokio::time::sleep(Duration::from_secs(5)).await;

    runtime.assert_tasks_ok().await;
    Ok(())
}

#[derive(Default)]
struct WakeCounter {
    wakes: AtomicUsize,
}

impl WakeCounter {
    fn wakes(&self) -> usize {
        self.wakes.load(Ordering::SeqCst)
    }
}

fn new_count_waker() -> (Waker, Arc<WakeCounter>) {
    // instance of WakeCounter
    let counter = Arc::new(WakeCounter::default());

    // convert
    let waker = unsafe { Waker::from_raw(raw_waker(counter.clone())) };
    (waker, counter)
}

fn raw_waker(counter: Arc<WakeCounter>) -> RawWaker {
    // Store an Arc<WakeCounter> behind the raw pointer.
    let ptr = Arc::into_raw(counter) as *const ();
    RawWaker::new(ptr, &VTABLE)
}

static VTABLE: RawWakerVTable =
    RawWakerVTable::new(clone_waker, wake_waker, wake_by_ref_waker, drop_waker);

unsafe fn clone_waker(data: *const ()) -> RawWaker {
    let arc = unsafe { Arc::<WakeCounter>::from_raw(data as *const WakeCounter) };
    let cloned = arc.clone();
    std::mem::forget(arc);
    raw_waker(cloned)
}

unsafe fn wake_waker(data: *const ()) {
    let arc = unsafe { Arc::<WakeCounter>::from_raw(data as *const WakeCounter) };
    arc.wakes.fetch_add(1, Ordering::SeqCst);
    // arc drops here
}

unsafe fn wake_by_ref_waker(data: *const ()) {
    let arc = unsafe { Arc::<WakeCounter>::from_raw(data as *const WakeCounter) };
    arc.wakes.fetch_add(1, Ordering::SeqCst);
    std::mem::forget(arc);
}

unsafe fn drop_waker(data: *const ()) {
    drop(unsafe { Arc::<WakeCounter>::from_raw(data as *const WakeCounter) });
}

/// A [`Runtime`] that tracks spawned tasks in a [`tokio::task::JoinSet`].
///
/// Provides [`PanicPropagatingRuntime::assert_tasks_ok`] to assert all tasks ran to completion
/// without errors.
#[derive(Debug)]
struct PanicPropagatingRuntime {
    tasks: Arc<std::sync::Mutex<tokio::task::JoinSet<()>>>,
}

impl PanicPropagatingRuntime {
    fn new() -> Self {
        Self {
            tasks: Arc::new(std::sync::Mutex::new(tokio::task::JoinSet::new())),
        }
    }

    /// Awaits all tracked tasks, panicking if any of them were cancelled or panicked.
    async fn assert_tasks_ok(&self) {
        // Avoid holding a mutex across awaits:
        let mut tasks = std::mem::replace(
            &mut *self.tasks.lock().unwrap(),
            tokio::task::JoinSet::new(),
        );
        while let Some(res) = tasks.join_next().await {
            if let Err(e) = res {
                panic!("spawned task panicked: {e}");
            }
        }
        assert!(tasks.is_empty(), "there were tasks remaining");
    }
}

impl crate::runtime::Runtime for PanicPropagatingRuntime {
    fn new_timer(&self, t: Instant) -> Pin<Box<dyn AsyncTimer>> {
        TokioRuntime.new_timer(t)
    }

    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        self.tasks.lock().unwrap().spawn(future);
    }

    fn wrap_udp_socket(&self, sock: UdpSocket) -> io::Result<Box<dyn AsyncUdpSocket>> {
        TokioRuntime.wrap_udp_socket(sock)
    }

    fn now(&self) -> Instant {
        TokioRuntime.now()
    }
}

/// An IPv4 and an IPv6 loopback socket, each routing its address family, in that order.
#[allow(clippy::type_complexity)]
fn v4_v6_sockets(
    runtime: &dyn crate::Runtime,
) -> (
    Vec<(Box<dyn AsyncUdpSocketNext>, Vec<SocketRoute>)>,
    [SocketAddr; 2],
) {
    let v4 = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let v6 = UdpSocket::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0)).unwrap();
    let addrs = [v4.local_addr().unwrap(), v6.local_addr().unwrap()];
    let sockets = [(v4, "0.0.0.0/0"), (v6, "::/0")]
        .into_iter()
        .map(|(socket, net)| {
            let socket = runtime.wrap_udp_socket_next(socket).unwrap();
            (socket, vec![SocketRoute::new(net.parse().unwrap())])
        })
        .collect();
    (sockets, addrs)
}

/// Connects a fresh client to `addr`, then reads one message from a stream the server opens.
async fn read_greeting(factory: &EndpointFactory, addr: SocketAddr) -> Bytes {
    let client = factory.endpoint_with_socket(
        "client",
        UdpSocket::bind(SocketAddr::new(addr.ip(), 0)).unwrap(),
    );
    let conn = client.connect(addr, "localhost").unwrap().await.unwrap();
    let mut stream = conn.accept_uni().await.unwrap();
    let msg = stream.read_to_end(usize::MAX).await.unwrap();
    conn.close(0u32.into(), b"done");
    msg.into()
}

/// Accepts `count` connections and sends `GREETING` on a stream to each.
fn serve_greetings(server: Endpoint, count: usize) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        for _ in 0..count {
            let conn = server.accept().await.unwrap().await.unwrap();
            let mut stream = conn.open_uni().await.unwrap();
            stream.write_all(GREETING).await.unwrap();
            stream.finish().unwrap();
            _ = stream.stopped().await;
        }
    })
}

const GREETING: &[u8] = b"hello";

/// An endpoint with an IPv4 and an IPv6 socket serves clients on both.
///
/// The endpoint keeps addresses as IPv6, so the IPv4 socket exercises the address mapping on
/// receive and the reverse mapping in its sender.
#[tokio::test]
async fn multiple_sockets() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let (sockets, addrs) = v4_v6_sockets(&TokioRuntime);
    let server = Endpoint::new_with_multiple_sockets(
        factory.endpoint_config.clone(),
        Some(factory.server_config()),
        sockets,
        Arc::new(TokioRuntime),
    )
    .unwrap();
    assert_eq!(server.local_addr().unwrap(), addrs[0]);

    let accept = serve_greetings(server.clone(), 2);
    for addr in addrs {
        assert_eq!(read_greeting(&factory, addr).await, GREETING);
    }
    accept.await.unwrap();
    server.close(0u32.into(), b"done");
    server.wait_idle().await;
}

/// The default `Runtime::wrap_udp_socket_next` works through a second, duplicated socket.
#[tokio::test]
async fn wrap_udp_socket_next_default() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let runtime = Arc::new(PanicPropagatingRuntime::new());
    let (sockets, addrs) = v4_v6_sockets(&*runtime);
    let server = Endpoint::new_with_multiple_sockets(
        factory.endpoint_config.clone(),
        Some(factory.server_config()),
        sockets,
        runtime,
    )
    .unwrap();

    let accept = serve_greetings(server.clone(), 1);
    assert_eq!(read_greeting(&factory, addrs[0]).await, GREETING);
    accept.await.unwrap();
}

/// An endpoint starts without sockets, and serves on each socket once it is added.
#[tokio::test]
async fn add_socket() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = Endpoint::new_with_multiple_sockets(
        factory.endpoint_config.clone(),
        Some(factory.server_config()),
        Vec::new(),
        Arc::new(TokioRuntime),
    )
    .unwrap();
    assert!(server.local_addr().is_err());

    let (sockets, addrs) = v4_v6_sockets(&TokioRuntime);
    let accept = serve_greetings(server.clone(), 2);
    for ((socket, routes), addr) in sockets.into_iter().zip(addrs) {
        server.add_socket(socket, routes).unwrap();
        assert_eq!(read_greeting(&factory, addr).await, GREETING);
    }
    assert_eq!(server.local_addr().unwrap(), addrs[0]);
    accept.await.unwrap();
}

/// A connection that started before a socket was added sends on it.
#[tokio::test]
async fn add_socket_reaches_connections() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = factory.endpoint("server");
    let server_addr = server.local_addr().unwrap();
    let accept = serve_greetings(server.clone(), 1);

    let (mut sockets, _) = v4_v6_sockets(&TokioRuntime);
    let (v4, v4_routes) = sockets.remove(0);
    let client = Endpoint::new_with_multiple_sockets(
        factory.endpoint_config.clone(),
        None,
        sockets,
        Arc::new(TokioRuntime),
    )
    .unwrap();
    client.set_default_client_config(factory.client_config());
    // No socket routes IPv4 yet, so the handshake can't get out.
    let connecting = client.connect(server_addr, "localhost").unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    client.add_socket(v4, v4_routes).unwrap();
    let conn = connecting.await.unwrap();
    let mut greeting = conn.accept_uni().await.unwrap();
    assert_eq!(greeting.read_to_end(usize::MAX).await.unwrap(), GREETING);
    conn.close(0u32.into(), b"done");
    accept.await.unwrap();
}

#[tokio::test]
async fn add_socket_fails_with_single_socket() {
    let factory = EndpointFactory::new();
    let server = factory.endpoint("server");
    let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let socket = crate::Runtime::wrap_udp_socket_next(&TokioRuntime, socket).unwrap();
    let err = server.add_socket(socket, Vec::new()).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
}

/// A socket wrapper whose receivers fail once told to.
#[derive(Debug)]
struct FailingSocket {
    inner: Box<dyn AsyncUdpSocketNext>,
    fail: Arc<std::sync::atomic::AtomicBool>,
}

impl AsyncUdpSocketNext for FailingSocket {
    fn create_sender(&self) -> Pin<Box<dyn crate::UdpSender>> {
        self.inner.create_sender()
    }

    fn create_receiver(&self) -> Option<Box<dyn UdpReceiver>> {
        Some(Box::new(FailingReceiver {
            inner: self.inner.create_receiver()?,
            fail: self.fail.clone(),
        }))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

#[derive(Debug)]
struct FailingReceiver {
    inner: Box<dyn UdpReceiver>,
    fail: Arc<std::sync::atomic::AtomicBool>,
}

impl UdpReceiver for FailingReceiver {
    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        meta: &mut [udp::RecvMeta],
    ) -> Poll<io::Result<usize>> {
        if self.fail.load(Ordering::SeqCst) {
            return Poll::Ready(Err(io::Error::other("test failure")));
        }
        self.inner.poll_recv(cx, bufs, meta)
    }
}

/// A socket whose receive fails stops receiving, and the endpoint keeps serving on the others.
#[tokio::test]
async fn failing_socket_keeps_endpoint() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let (mut sockets, addrs) = v4_v6_sockets(&TokioRuntime);
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (v4, routes) = sockets.remove(0);
    let v4 = FailingSocket {
        inner: v4,
        fail: fail.clone(),
    };
    sockets.insert(0, (Box::new(v4), routes));
    let server = Endpoint::new_with_multiple_sockets(
        factory.endpoint_config.clone(),
        Some(factory.server_config()),
        sockets,
        Arc::new(TokioRuntime),
    )
    .unwrap();

    // Fail the IPv4 socket by sending it a datagram, so its receive task runs into the error.
    fail.store(true, Ordering::SeqCst);
    UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .unwrap()
        .send_to(b"x", addrs[0])
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let accept = serve_greetings(server.clone(), 1);
    assert_eq!(read_greeting(&factory, addrs[1]).await, GREETING);
    accept.await.unwrap();
}

#[tokio::test]
async fn rebind_fails_with_multiple_sockets() {
    let factory = EndpointFactory::new();
    let (sockets, _) = v4_v6_sockets(&TokioRuntime);
    let server = Endpoint::new_with_multiple_sockets(
        factory.endpoint_config.clone(),
        Some(factory.server_config()),
        sockets,
        Arc::new(TokioRuntime),
    )
    .unwrap();
    let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let err = server.rebind(socket).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
}

/// Lets a test block and unblock every sender a socket creates.
#[derive(Debug)]
struct GatedSocket {
    inner: Box<dyn AsyncUdpSocketNext>,
    gate: Arc<Gate>,
}

/// Blocks senders while closed, and wakes them when opened.
#[derive(Debug, Default)]
struct Gate {
    closed: std::sync::atomic::AtomicBool,
    /// Contents of every send attempt while closed
    blocked: std::sync::Mutex<Vec<Vec<u8>>>,
    wakers: std::sync::Mutex<Vec<Waker>>,
}

impl Gate {
    fn open(&self) {
        self.closed.store(false, Ordering::SeqCst);
        for waker in self.wakers.lock().unwrap().drain(..) {
            waker.wake();
        }
    }
}

impl AsyncUdpSocketNext for GatedSocket {
    fn create_sender(&self) -> Pin<Box<dyn crate::UdpSender>> {
        Box::pin(GatedSender {
            inner: self.inner.create_sender(),
            gate: self.gate.clone(),
        })
    }

    fn create_receiver(&self) -> Option<Box<dyn UdpReceiver>> {
        self.inner.create_receiver()
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

#[derive(Debug)]
struct GatedSender {
    inner: Pin<Box<dyn crate::UdpSender>>,
    gate: Arc<Gate>,
}

impl crate::UdpSender for GatedSender {
    fn poll_send(
        self: Pin<&mut Self>,
        transmit: &udp::Transmit<'_>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.gate.closed.load(Ordering::SeqCst) {
            this.gate
                .blocked
                .lock()
                .unwrap()
                .push(transmit.contents.to_vec());
            this.gate.wakers.lock().unwrap().push(cx.waker().clone());
            return Poll::Pending;
        }
        this.inner.as_mut().poll_send(transmit, cx)
    }

    fn max_transmit_segments(&self) -> NonZeroUsize {
        self.inner.max_transmit_segments()
    }
}

/// A transmit blocked by its socket waits, and goes out once the socket is writable again
///
/// No other transmit is built for that socket in the meantime.
#[tokio::test]
async fn blocked_socket_resumes() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = factory.endpoint("server");
    let server_addr = server.local_addr().unwrap();
    let accept = serve_greetings(server.clone(), 1);

    let (sockets, _) = v4_v6_sockets(&TokioRuntime);
    let gate = Arc::new(Gate::default());
    let sockets = sockets
        .into_iter()
        .map(|(inner, routes)| {
            let socket = GatedSocket {
                inner,
                gate: gate.clone(),
            };
            (Box::new(socket) as Box<dyn AsyncUdpSocketNext>, routes)
        })
        .collect();
    let client = Endpoint::new_with_multiple_sockets(
        factory.endpoint_config.clone(),
        None,
        sockets,
        Arc::new(TokioRuntime),
    )
    .unwrap();
    client.set_default_client_config(factory.client_config());
    let conn = client
        .connect(server_addr, "localhost")
        .unwrap()
        .await
        .unwrap();

    // Close the gate, then make the connection send.
    gate.closed.store(true, Ordering::SeqCst);
    let mut stream = conn.open_uni().await.unwrap();
    stream.write_all(b"ping").await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    {
        let blocked = gate.blocked.lock().unwrap();
        assert!(!blocked.is_empty(), "the connection did not try to send");
        // Retries offer the same transmit again, but no new one is built for the socket.
        assert!(blocked.iter().all(|contents| *contents == blocked[0]));
    }

    gate.open();
    let mut greeting = conn.accept_uni().await.unwrap();
    assert_eq!(greeting.read_to_end(usize::MAX).await.unwrap(), GREETING);
    conn.close(0u32.into(), b"done");
    accept.await.unwrap();
}

/// Counts the sends of a socket.
#[derive(Debug)]
struct CountingSocket {
    inner: Box<dyn AsyncUdpSocketNext>,
    sends: Arc<AtomicUsize>,
}

impl AsyncUdpSocketNext for CountingSocket {
    fn create_sender(&self) -> Pin<Box<dyn crate::UdpSender>> {
        Box::pin(CountingSender {
            inner: self.inner.create_sender(),
            sends: self.sends.clone(),
        })
    }

    fn create_receiver(&self) -> Option<Box<dyn UdpReceiver>> {
        self.inner.create_receiver()
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

#[derive(Debug)]
struct CountingSender {
    inner: Pin<Box<dyn crate::UdpSender>>,
    sends: Arc<AtomicUsize>,
}

impl crate::UdpSender for CountingSender {
    fn poll_send(
        self: Pin<&mut Self>,
        transmit: &udp::Transmit<'_>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.sends.fetch_add(1, Ordering::Relaxed);
        this.inner.as_mut().poll_send(transmit, cx)
    }

    fn max_transmit_segments(&self) -> NonZeroUsize {
        self.inner.max_transmit_segments()
    }
}

/// Serves echo clients from `sockets`, all bound to one address, and checks each socket sent.
///
/// The sockets get the same routes, so they share one entry of the route table.
async fn sends_spread_over(sockets: Vec<UdpSocket>) {
    const CLIENTS: usize = 8;
    const PAYLOAD: usize = 64 * 1024;
    let factory = EndpointFactory::new();
    let addr = sockets[0].local_addr().unwrap();
    let routes = vec![SocketRoute::new("0.0.0.0/0".parse().unwrap())];
    let mut sends = Vec::new();
    let sockets = sockets
        .into_iter()
        .map(|socket| {
            let socket = CountingSocket {
                inner: crate::Runtime::wrap_udp_socket_next(&TokioRuntime, socket).unwrap(),
                sends: Arc::default(),
            };
            sends.push(socket.sends.clone());
            (
                Box::new(socket) as Box<dyn AsyncUdpSocketNext>,
                routes.clone(),
            )
        })
        .collect();
    let server = Endpoint::new_with_multiple_sockets(
        factory.endpoint_config.clone(),
        Some(factory.server_config()),
        sockets,
        Arc::new(TokioRuntime),
    )
    .unwrap();
    assert_eq!(server.local_addr().unwrap(), addr);

    // Echoes one stream per connection.
    let accept = tokio::spawn(async move {
        let mut echoes = tokio::task::JoinSet::new();
        for _ in 0..CLIENTS {
            let incoming = server.accept().await.unwrap();
            echoes.spawn(async move {
                let conn = incoming.await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let data = recv.read_to_end(usize::MAX).await.unwrap();
                send.write_all(&data).await.unwrap();
                send.finish().unwrap();
                conn.closed().await;
            });
        }
        echoes.join_all().await;
    });

    let mut clients = tokio::task::JoinSet::new();
    for i in 0..CLIENTS {
        let client = factory.endpoint_with_socket(
            "client",
            UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap(),
        );
        clients.spawn(async move {
            let conn = client.connect(addr, "localhost").unwrap().await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            let data = vec![i as u8; PAYLOAD];
            send.write_all(&data).await.unwrap();
            send.finish().unwrap();
            let echo = recv.read_to_end(usize::MAX).await.unwrap();
            assert_eq!(echo, data);
            conn.close(0u32.into(), b"done");
            client.wait_idle().await;
        });
    }
    clients.join_all().await;
    accept.await.unwrap();

    let sends = sends
        .iter()
        .map(|sends| sends.load(Ordering::Relaxed))
        .collect::<Vec<_>>();
    info!(?sends, "sends per socket");
    // Connections take turns on the sockets, so every socket sends for some of them.
    assert!(sends.iter().all(|&sends| sends > 0), "{sends:?}");
}

/// Connections spread their sends over sockets with the same address and routes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_address_sockets_share_sends() {
    let _guard = subscribe();
    let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let sockets = (0..4).map(|_| socket.try_clone().unwrap()).collect();
    sends_spread_over(sockets).await;
}

/// Sockets from `bind_parallel_sockets` share the sends of an endpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_sockets() {
    let _guard = subscribe();
    let sockets = crate::bind_parallel_sockets(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        NonZeroUsize::new(4).unwrap(),
    )
    .unwrap();
    sends_spread_over(sockets).await;
}

/// `Endpoint::server_parallel` serves clients on several sockets of one address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_parallel() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = Endpoint::server_parallel(
        factory.server_config(),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        NonZeroUsize::new(4).unwrap(),
    )
    .unwrap();
    let addr = server.local_addr().unwrap();
    assert_ne!(addr.port(), 0);

    let accept = serve_greetings(server.clone(), 4);
    for _ in 0..4 {
        assert_eq!(read_greeting(&factory, addr).await, GREETING);
    }
    accept.await.unwrap();
}

/// A dual-stack `Endpoint::server_parallel` serves IPv4 and IPv6 clients.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_parallel_dual_stack() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = Endpoint::server_parallel(
        factory.server_config(),
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        NonZeroUsize::new(3).unwrap(),
    )
    .unwrap();
    let port = server.local_addr().unwrap().port();
    let probe = crate::bind_parallel_sockets(
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        NonZeroUsize::MIN,
    )
    .unwrap();
    let dual_stack = !socket2::SockRef::from(&probe[0]).only_v6().unwrap();

    let mut addrs = vec![SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port)];
    if dual_stack {
        addrs.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
    }
    let accept = serve_greetings(server.clone(), addrs.len());
    for addr in addrs {
        assert_eq!(read_greeting(&factory, addr).await, GREETING);
    }
    accept.await.unwrap();
}

#[test]
fn bind_parallel_sockets_shares_the_port() {
    let count = NonZeroUsize::new(4).unwrap();
    let sockets =
        crate::bind_parallel_sockets(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), count)
            .unwrap();
    assert_eq!(sockets.len(), 4);
    let addr = sockets[0].local_addr().unwrap();
    assert_ne!(addr.port(), 0);
    for socket in &sockets {
        assert_eq!(socket.local_addr().unwrap(), addr);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        assert!(socket2::SockRef::from(socket).reuse_port().unwrap());
    }
}

#[test]
fn bind_parallel_sockets_dual_stack_on_all() {
    let sockets = crate::bind_parallel_sockets(
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        NonZeroUsize::new(3).unwrap(),
    )
    .unwrap();
    let only_v6 = |socket| socket2::SockRef::from(socket).only_v6().unwrap();
    for socket in &sockets {
        assert_eq!(only_v6(socket), only_v6(&sockets[0]));
    }
}
