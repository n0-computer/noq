//! Measures how much UDP payload a link carries, with the same socket code that noq uses.
//!
//! The sender writes GSO batches as fast as the socket takes them; the receiver reads with GRO
//! and reports the payload it received. Run the receiver first:
//!
//! ```sh
//! cargo run --release -p noq-udp --example udp_blast -- recv 0.0.0.0:9000
//! cargo run --release -p noq-udp --example udp_blast -- send <RECEIVER>:9000 --seconds 10
//! ```
//!
//! Options for `send`: `--seconds N` (default 10), `--segments N` (GSO segments per send call,
//! default 44, capped by the platform), `--payload N` (bytes per datagram, default 1472, which
//! fills a 1500-byte MTU over IPv4). The receiver stops 2 s after the last datagram.

use std::{
    env,
    io::{self, IoSliceMut},
    net::{SocketAddr, UdpSocket},
    process,
    time::{Duration, Instant},
};

use noq_udp::{BATCH_SIZE, RecvMeta, Transmit, UdpSocketState};

const BUFFER_SIZE: usize = 16 << 20;
const IDLE: Duration = Duration::from_secs(2);

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("send") if args.len() >= 2 => send(&args[1], &args[2..]),
        Some("recv") if args.len() >= 2 => recv(&args[1]),
        _ => {
            eprintln!(
                "usage: udp_blast recv <BIND> | send <DEST> [--seconds N] [--segments N] [--payload N]"
            );
            process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        process::exit(1);
    }
}

/// Returns the value of `--name` in `args`, or `default`.
fn option(args: &[String], name: &str, default: usize) -> usize {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(|v| v.parse().expect("option value must be a number"))
        .unwrap_or(default)
}

fn send(dest: &str, args: &[String]) -> io::Result<()> {
    let destination: SocketAddr = dest.parse().map_err(io::Error::other)?;
    let seconds = option(args, "--seconds", 10);
    let payload = option(args, "--payload", 1472);
    let bind: SocketAddr = if destination.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    }
    .parse()
    .unwrap();
    let socket = UdpSocket::bind(bind)?;
    let state = UdpSocketState::new((&socket).into())?;
    // UdpSocketState::new makes the socket non-blocking; block instead of spinning when full
    socket.set_nonblocking(false)?;
    state
        .set_send_buffer_size((&socket).into(), BUFFER_SIZE)
        .ok();
    // A GSO send is one UDP datagram, so its payload must fit in 65,507 bytes
    let segments = option(args, "--segments", 44)
        .min(state.max_gso_segments().get())
        .min(65_507 / payload)
        .max(1);
    println!(
        "sending to {destination}: {payload}-byte datagrams, {segments} per send call, {seconds} s"
    );

    let contents = vec![0xab_u8; segments * payload];
    let transmit = Transmit {
        destination,
        ecn: None,
        contents: &contents,
        segment_size: (segments > 1).then_some(payload),
        src_ip: None,
    };
    let start = Instant::now();
    let end = start + Duration::from_secs(seconds as u64);
    let (mut calls, mut bytes) = (0u64, 0u64);
    while Instant::now() < end {
        // The socket is blocking, so this waits for buffer space instead of failing
        state.try_send((&socket).into(), &transmit)?;
        calls += 1;
        bytes += contents.len() as u64;
    }
    let secs = start.elapsed().as_secs_f64();
    println!(
        "sent {bytes} bytes in {secs:.2} s: {:.2} Gbit/s of UDP payload, {:.0} packets/s, {calls} send calls",
        bytes as f64 * 8.0 / secs / 1e9,
        (bytes / payload as u64) as f64 / secs,
    );
    Ok(())
}

fn recv(bind: &str) -> io::Result<()> {
    let socket = UdpSocket::bind(bind)?;
    let state = UdpSocketState::new((&socket).into())?;
    // UdpSocketState::new makes the socket non-blocking; block with a timeout instead
    socket.set_nonblocking(false)?;
    state
        .set_recv_buffer_size((&socket).into(), BUFFER_SIZE)
        .ok();
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    println!(
        "receiving on {}, GRO up to {} segments, receive buffer {} bytes",
        socket.local_addr()?,
        state.gro_segments(),
        state.recv_buffer_size((&socket).into())?,
    );

    // Each buffer holds one GRO datagram of up to 64 KiB
    let mut storage = vec![0u8; BATCH_SIZE * 65_536];
    let mut metas = [RecvMeta::default(); BATCH_SIZE];
    let (mut first, mut last) = (None::<Instant>, Instant::now());
    let (mut bytes, mut datagrams, mut reads) = (0u64, 0u64, 0u64);
    let mut next_report = Instant::now() + Duration::from_secs(1);
    let mut report_bytes = 0u64;
    loop {
        let mut bufs: Vec<IoSliceMut<'_>> =
            storage.chunks_mut(65_536).map(IoSliceMut::new).collect();
        match state.recv((&socket).into(), &mut bufs, &mut metas) {
            Ok(n) => {
                let now = Instant::now();
                first.get_or_insert(now);
                last = now;
                for meta in &metas[..n] {
                    bytes += meta.len as u64;
                    datagrams += meta.len.div_ceil(meta.stride.max(1)) as u64;
                }
                reads += n as u64;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e),
        }
        let now = Instant::now();
        if first.is_some() && now >= next_report {
            println!("  {:.2} Gbit/s", (bytes - report_bytes) as f64 * 8.0 / 1e9);
            report_bytes = bytes;
            next_report += Duration::from_secs(1);
        }
        if let Some(first) = first
            && now.duration_since(last) > IDLE
        {
            let secs = last.duration_since(first).as_secs_f64().max(1e-9);
            println!(
                "received {bytes} bytes in {secs:.2} s: {:.2} Gbit/s of UDP payload, {:.0} packets/s, {:.1} packets per received datagram (GRO)",
                bytes as f64 * 8.0 / secs / 1e9,
                datagrams as f64 / secs,
                datagrams as f64 / reads.max(1) as f64,
            );
            return Ok(());
        }
    }
}
