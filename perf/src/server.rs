#[cfg(feature = "json-output")]
use std::{fs::File, io::Write, path::Path};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use bytes::Bytes;
use clap::Parser;
use noq::{TokioRuntime, crypto::rustls::QuicServerConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, pem::PemObject};
use tracing::{debug, error, info};

use crate::{CommonOpt, PERF_CIPHER_SUITES, noprotection::NoProtectionServerConfig};

#[derive(Parser)]
#[clap(name = "server")]
pub struct Opt {
    /// Address to listen on
    #[clap(long = "listen", default_value = "[::]:4433")]
    listen: SocketAddr,
    /// TLS private key in DER format
    #[clap(short = 'k', long = "key", requires = "cert")]
    key: Option<PathBuf>,
    /// TLS certificate in PEM format
    #[clap(short = 'c', long = "cert", requires = "key")]
    cert: Option<PathBuf>,
    /// Print the server's throughput every this many seconds
    ///
    /// Counts stream payload received and sent over all connections. 0 disables it.
    #[clap(long, default_value = "0")]
    stats_interval: u64,
    /// File path to write the `--stats-interval` records to, as one JSON object per line. If
    /// the file is '-', stdout will be used instead of the human-readable lines
    #[cfg(feature = "json-output")]
    #[clap(long)]
    json: Option<PathBuf>,
    /// Common options
    #[command(flatten)]
    common: CommonOpt,
}

pub async fn run(opt: Opt) -> Result<()> {
    let (key, cert) = match (&opt.key, &opt.cert) {
        (Some(key), Some(cert)) => (
            PrivateKeyDer::from_pem_file(key).context("reading private key")?,
            CertificateDer::pem_file_iter(cert)
                .context("reading certificate chain file")?
                .collect::<Result<_, _>>()
                .context("reading certificate chain")?,
        ),
        _ => {
            let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
            (
                PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
                vec![CertificateDer::from(cert.cert)],
            )
        }
    };

    let default_provider = rustls::crypto::ring::default_provider();
    let provider = rustls::crypto::CryptoProvider {
        cipher_suites: PERF_CIPHER_SUITES.into(),
        ..default_provider
    };

    let mut crypto = rustls::ServerConfig::builder_with_provider(provider.into())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(cert, key)
        .unwrap();
    crypto.alpn_protocols = vec![b"perf".to_vec()];

    if opt.common.keylog {
        crypto.key_log = Arc::new(rustls::KeyLogFile::new());
    }

    let transport = opt.common.build_transport_config(
        #[cfg(feature = "qlog")]
        "perf-server",
    )?;

    let crypto = QuicServerConfig::try_from(crypto)?;
    let mut config = noq::ServerConfig::with_crypto(match opt.common.no_protection {
        true => Arc::new(NoProtectionServerConfig::new(crypto)),
        false => Arc::new(crypto),
    });
    config.transport_config(Arc::new(transport));

    let socket = opt.common.bind_socket(opt.listen)?;

    let mut endpoint_cfg = noq::EndpointConfig::default();
    endpoint_cfg.max_udp_payload_size(opt.common.max_udp_payload_size)?;

    let endpoint = noq::Endpoint::new(endpoint_cfg, Some(config), socket, Arc::new(TokioRuntime))
        .context("creating endpoint")?;

    info!("listening on {}", endpoint.local_addr().unwrap());

    if opt.stats_interval > 0 {
        #[cfg(feature = "json-output")]
        let output = match &opt.json {
            None => StatsOutput {
                text: true,
                json: None,
            },
            Some(path) if path == Path::new("-") => StatsOutput {
                text: false,
                json: Some(Box::new(std::io::stdout())),
            },
            Some(path) => StatsOutput {
                text: true,
                json: Some(Box::new(
                    File::create(path).with_context(|| format!("creating {}", path.display()))?,
                )),
            },
        };
        #[cfg(not(feature = "json-output"))]
        let output = StatsOutput { text: true };
        tokio::spawn(print_server_stats(
            Duration::from_secs(opt.stats_interval),
            output,
        ));
    }

    let opt = Arc::new(opt);

    let accept = async {
        while let Some(handshake) = endpoint.accept().await {
            let opt = opt.clone();
            tokio::spawn(async move {
                if let Err(e) = handle(handshake, opt).await {
                    error!("connection lost: {:#}", e);
                }
            });
        }
    };
    tokio::select! {
        _ = accept => {}
        _ = stop_signal() => {
            info!("shutting down");
            endpoint.close(0u32.into(), b"shutdown");
            // A peer that is gone must not hold the exit back.
            let _ = tokio::time::timeout(Duration::from_secs(2), endpoint.wait_idle()).await;
        }
    }

    Ok(())
}

/// Resolves on SIGTERM or ctrl-c.
#[cfg(unix)]
async fn stop_signal() {
    let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    else {
        let _ = tokio::signal::ctrl_c().await;
        return;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

/// Resolves on ctrl-c.
#[cfg(not(unix))]
async fn stop_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

/// Stream payload the server sent, for `--stats-interval`
static SENT: AtomicU64 = AtomicU64::new(0);
/// Stream payload the server received, for `--stats-interval`
static RECEIVED: AtomicU64 = AtomicU64::new(0);

/// Where `--stats-interval` prints the server's throughput to
struct StatsOutput {
    /// Whether to print human-readable lines on stdout
    text: bool,
    /// Where to write one JSON object per line, see `--json`
    #[cfg(feature = "json-output")]
    json: Option<Box<dyn Write + Send>>,
}

/// The stream payload the server moved in one `--stats-interval`
#[cfg_attr(feature = "json-output", derive(serde::Serialize))]
struct ServerInterval {
    secs: f64,
    sent_bytes: u64,
    received_bytes: u64,
}

/// A JSON line of `--json`: `{"server_interval": {...}}`
#[cfg(feature = "json-output")]
#[derive(serde::Serialize)]
struct ServerIntervalLine<'a> {
    server_interval: &'a ServerInterval,
}

impl ServerInterval {
    /// Returns the throughput of `bytes` in this interval, in Mb/s
    fn mbps(&self, bytes: u64) -> f64 {
        bytes as f64 * 8.0 / 1000.0 / 1000.0 / self.secs
    }
}

/// Prints the server's throughput every `interval`
async fn print_server_stats(interval: Duration, output: StatsOutput) {
    #[cfg(feature = "json-output")]
    let mut json = output.json;
    let mut last = Instant::now();
    loop {
        tokio::time::sleep(interval).await;
        let now = Instant::now();
        let stats = ServerInterval {
            secs: now.duration_since(last).as_secs_f64(),
            sent_bytes: SENT.swap(0, Ordering::Relaxed),
            received_bytes: RECEIVED.swap(0, Ordering::Relaxed),
        };
        last = now;
        if output.text {
            println!(
                "Throughput in the last {:.2?}: {:.2} Mb/s received, {:.2} Mb/s sent",
                Duration::from_secs_f64(stats.secs),
                stats.mbps(stats.received_bytes),
                stats.mbps(stats.sent_bytes),
            );
        }
        #[cfg(feature = "json-output")]
        if let Some(out) = &mut json {
            let line = ServerIntervalLine {
                server_interval: &stats,
            };
            let written = serde_json::to_writer(&mut *out, &line)
                .map_err(std::io::Error::from)
                .and_then(|()| writeln!(out))
                .and_then(|()| out.flush());
            if let Err(err) = written {
                error!("writing server stats failed: {err}");
                return;
            }
        }
    }
}

async fn handle(handshake: noq::Incoming, opt: Arc<Opt>) -> Result<()> {
    let connection = handshake.await.context("handshake failed")?;

    debug!(
        "{} connected",
        connection
            .path(noq::PathId::ZERO)
            .expect("path open after connect")
            .remote_address()
            .expect("path is alive")
    );
    tokio::try_join!(
        drive_uni(connection.clone()),
        drive_bi(connection.clone()),
        conn_stats(connection, opt)
    )?;
    Ok(())
}

async fn conn_stats(connection: noq::Connection, opt: Arc<Opt>) -> Result<()> {
    if opt.common.conn_stats {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            println!("{:?}\n", connection.stats());
        }
    }

    Ok(())
}

async fn drive_uni(connection: noq::Connection) -> Result<()> {
    while let Ok(stream) = connection.accept_uni().await {
        let connection = connection.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_uni(connection, stream).await {
                error!("request failed: {:#}", e);
            }
        });
    }
    Ok(())
}

async fn handle_uni(connection: noq::Connection, stream: noq::RecvStream) -> Result<()> {
    let bytes = read_req(stream).await?;
    let response = connection.open_uni().await?;
    respond(bytes, response).await?;
    Ok(())
}

async fn drive_bi(connection: noq::Connection) -> Result<()> {
    while let Ok((send, recv)) = connection.accept_bi().await {
        tokio::spawn(async move {
            if let Err(e) = handle_bi(send, recv).await {
                error!("request failed: {:#}", e);
            }
        });
    }
    Ok(())
}

async fn handle_bi(send: noq::SendStream, recv: noq::RecvStream) -> Result<()> {
    let bytes = read_req(recv).await?;
    respond(bytes, send).await?;
    Ok(())
}

async fn read_req(mut stream: noq::RecvStream) -> Result<u64> {
    let mut buf = [0; 8];
    stream
        .read_exact(&mut buf)
        .await
        .context("reading request")?;
    let n = u64::from_be_bytes(buf);
    debug!("got req for {} bytes on {}", n, stream.id());
    drain_stream(stream).await?;
    Ok(n)
}

async fn drain_stream(mut stream: noq::RecvStream) -> Result<()> {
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
    while let Some(n) = stream.read_many_chunks(&mut bufs[..]).await? {
        let bytes: usize = bufs[..n].iter().map(|b| b.len()).sum();
        RECEIVED.fetch_add(bytes as u64, Ordering::Relaxed);
    }
    debug!("finished reading {}", stream.id());
    Ok(())
}

async fn respond(mut bytes: u64, mut stream: noq::SendStream) -> Result<()> {
    static DATA: [u8; 1024 * 1024] = [42; 1024 * 1024];

    while bytes > 0 {
        let chunk_len = bytes.min(DATA.len() as u64);
        stream
            .write_chunk(Bytes::from_static(&DATA[..chunk_len as usize]))
            .await
            .context("sending response")?;
        SENT.fetch_add(chunk_len, Ordering::Relaxed);
        bytes -= chunk_len;
    }
    debug!("finished responding on {}", stream.id());
    Ok(())
}
