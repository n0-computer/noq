#![cfg(all(feature = "ring-ml-kem", feature = "runtime-tokio"))]

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
};

use noq::{
    ClientConfig, Connection, Endpoint, ServerConfig,
    crypto::rustls::{HandshakeData, QuicClientConfig, QuicServerConfig, X25519MLKEM768},
};
use rustls::{
    Error, NamedGroup, RootCertStore,
    crypto::{ActiveKeyExchange, CryptoProvider, SupportedKxGroup, ring},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
    version::TLS13,
};

#[tokio::test]
async fn ring_peers_negotiate_x25519mlkem768() {
    let groups = negotiated_groups(ring_with_x25519mlkem768(), ring_with_x25519mlkem768()).await;
    assert_eq!(groups, [Some(NamedGroup::X25519MLKEM768); 2]);
}

#[cfg(feature = "aws-lc-rs")]
#[tokio::test]
async fn ring_client_negotiates_x25519mlkem768_with_aws_lc_rs_server() {
    let groups =
        negotiated_groups(ring_with_x25519mlkem768(), aws_lc_rs_with_x25519mlkem768()).await;
    assert_eq!(groups, [Some(NamedGroup::X25519MLKEM768); 2]);
}

#[cfg(feature = "aws-lc-rs")]
#[tokio::test]
async fn aws_lc_rs_client_negotiates_x25519mlkem768_with_ring_server() {
    let groups =
        negotiated_groups(aws_lc_rs_with_x25519mlkem768(), ring_with_x25519mlkem768()).await;
    assert_eq!(groups, [Some(NamedGroup::X25519MLKEM768); 2]);
}

#[tokio::test]
async fn ring_client_negotiates_x25519_with_stock_ring_server_without_retry() {
    // Only a HelloRetryRequest would start the plain X25519 group, and its start fails.
    let client = CryptoProvider {
        kx_groups: vec![X25519MLKEM768, &ComponentOnlyX25519],
        ..ring::default_provider()
    };
    let groups = negotiated_groups(client, ring::default_provider()).await;
    assert_eq!(groups, [Some(NamedGroup::X25519); 2]);
}

#[derive(Debug)]
struct ComponentOnlyX25519;

impl SupportedKxGroup for ComponentOnlyX25519 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        Err(Error::General(
            "X25519 started after a HelloRetryRequest".into(),
        ))
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

fn ring_with_x25519mlkem768() -> CryptoProvider {
    CryptoProvider {
        kx_groups: vec![X25519MLKEM768, ring::kx_group::X25519],
        ..ring::default_provider()
    }
}

#[cfg(feature = "aws-lc-rs")]
fn aws_lc_rs_with_x25519mlkem768() -> CryptoProvider {
    use rustls::crypto::aws_lc_rs::{self, kx_group};

    CryptoProvider {
        kx_groups: vec![kx_group::X25519MLKEM768, kx_group::X25519],
        ..aws_lc_rs::default_provider()
    }
}

async fn negotiated_groups(
    client: CryptoProvider,
    server: CryptoProvider,
) -> [Option<NamedGroup>; 2] {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let cert = CertificateDer::from(cert.cert);

    let server_crypto = rustls::ServerConfig::builder_with_provider(Arc::new(server))
        .with_protocol_versions(&[&TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key.into())
        .unwrap();
    let server_config =
        ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(server_crypto).unwrap()));
    let server =
        Endpoint::server(server_config, SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();

    let mut roots = RootCertStore::empty();
    roots.add(cert).unwrap();
    let client_crypto = rustls::ClientConfig::builder_with_provider(Arc::new(client))
        .with_protocol_versions(&[&TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let client = Endpoint::client(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
    client.set_default_client_config(ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(client_crypto).unwrap(),
    )));

    let server_addr = server.local_addr().unwrap();
    let (client_connection, server_connection) = tokio::join!(
        async {
            client
                .connect(server_addr, "localhost")
                .unwrap()
                .await
                .unwrap()
        },
        async { server.accept().await.unwrap().await.unwrap() },
    );
    [
        negotiated_group(&client_connection),
        negotiated_group(&server_connection),
    ]
}

fn negotiated_group(connection: &Connection) -> Option<NamedGroup> {
    connection
        .handshake_data()
        .unwrap()
        .downcast::<HandshakeData>()
        .unwrap()
        .negotiated_key_exchange_group
}
