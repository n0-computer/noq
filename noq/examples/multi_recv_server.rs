//! This example demonstrates a server that receives on several sockets in parallel.
//!
//! The server binds one socket per available CPU to the same address with
//! `Endpoint::server_parallel`. The endpoint receives from each socket in its own task, so on a
//! multi-threaded runtime it receives in parallel. A few clients then connect and get a message
//! echoed.
//!
//! Checkout the `README.md` for guidance.

use std::{
    error::Error,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    thread,
};

use noq::Endpoint;

mod common;
use common::{configure_server, make_client_endpoint};

type BoxError = Box<dyn Error + Send + Sync + 'static>;

const CLIENTS: usize = 8;

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let (server_config, server_cert) = configure_server()?;
    let receivers = thread::available_parallelism()?;
    let server = Endpoint::server_parallel(
        server_config,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        receivers,
    )?;
    let server_addr = server.local_addr()?;
    println!("[server] listening on {server_addr} with {receivers} receive tasks");

    tokio::spawn(async move {
        while let Some(incoming) = server.accept().await {
            // Accept in a task of its own, so that handshakes do not wait for each other.
            tokio::spawn(async move {
                let connection = incoming.await?;
                let (mut send, mut recv) = connection.accept_bi().await?;
                let msg = recv.read_to_end(usize::MAX).await?;
                send.write_all(&msg).await?;
                send.finish()?;
                connection.closed().await;
                Ok::<_, BoxError>(())
            });
        }
    });

    let mut clients = tokio::task::JoinSet::new();
    for i in 0..CLIENTS {
        let client = make_client_endpoint(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            &[&server_cert],
        )?;
        clients.spawn(async move {
            let connection = client.connect(server_addr, "localhost")?.await?;
            let (mut send, mut recv) = connection.open_bi().await?;
            send.write_all(format!("hello from client {i}").as_bytes())
                .await?;
            send.finish()?;
            let echo = recv.read_to_end(usize::MAX).await?;
            println!("[client {i}] echo: {}", String::from_utf8_lossy(&echo));
            connection.close(0u32.into(), b"done");
            client.wait_idle().await;
            Ok::<_, BoxError>(())
        });
    }
    for result in clients.join_all().await {
        result?;
    }
    Ok(())
}
