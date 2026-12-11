use alloc::{
    boxed::Box,
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    vec,
    vec::Vec,
};
use core::{
    cmp, mem,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::{NonZeroU32, NonZeroUsize},
    str,
};
use std::{
    io::{self, Write},
    net::ToSocketAddrs,
    print,
    sync::{LazyLock, Mutex},
};

use assert_matches::assert_matches;
use bytes::{Bytes, BytesMut};
use rand::{Rng, SeedableRng, rngs::StdRng};
use rustls::{
    KeyLogFile,
    client::WebPkiServerVerifier,
    pki_types::{CertificateDer, PrivateKeyDer},
};
use tracing::{debug, info, info_span, trace};

use crate::connection::timer::Timer;
use crate::crypto::rustls::{QuicClientConfig, QuicServerConfig, configured_provider};
use crate::{
    ClientConfig, ClosePathError, ClosedPath, Connection, ConnectionError, ConnectionEvent,
    ConnectionHandle, ConnectionStats, DatagramEvent, Datagrams, Dir, Duration, EcnCodepoint,
    Endpoint, EndpointConfig, EndpointEvent, Event, FourTuple, HashMap, HashSet, Incoming, Instant,
    MultipathNotNegotiated, NetworkChangeHint, PathAbandonReason, PathError, PathId, PathStats,
    PathStatus, RecvStream, SendStream, ServerConfig, SetPathStatusError, Side, StreamId, Streams,
    SystemTime, TokenLog, TokenReuseError, Transmit, TransportConfig, VarInt,
    config::MtuDiscoveryConfig, congestion::Controller, n0_nat_traversal,
};

pub(super) const DEFAULT_MTU: usize = 1452;
const MAX_MULTIPATH_PATHS: u32 = 3;
const MAX_QNT_ADDRS: u8 = 8;

#[derive(Debug)]
pub(super) struct Pair {
    pub(super) server: TestEndpoint,
    pub(super) client: TestEndpoint,
    /// Start time
    pub(super) epoch: Instant,
    /// Current time
    pub(super) time: Instant,
    /// Simulates the maximum size allowed for UDP payloads by the link.
    ///
    /// Packets exceeding this size will be dropped.
    pub(super) mtu: usize,
    /// Simulates explicit congestion notification
    pub(super) congestion_experienced: bool,
    /// Replaces the ECN codepoint of every delivered datagram after any marking, as a path that
    /// bleaches the field (`Some(None)`) or re-marks it
    pub(super) rewrite_ecn: Option<Option<EcnCodepoint>>,
    /// Number of spin bit flips
    pub(super) spins: u64,
    /// The routing table used for resolving addresses observed for incoming packets
    /// and determining whether they should get lost.
    pub(super) routes: Routing,
    last_spin: bool,
}

impl Pair {
    /// The default client address of the pair.
    ///
    /// IPv6 address `::1:1`. This is a normal unicast address.
    /// - `::1:1` is for the first client address.
    /// - `::1:0/112` is the subnet used for all client addresses.
    pub(super) const CLIENT_ADDR: SocketAddr =
        SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 1, 1)), 1);
    /// The default server address of the pair.
    ///
    /// IPv6 address `::2:1`. This is a normal unicast address.
    /// - `::2:1` is for the first server address.
    /// - `::2:0/112` is the subnet used for all server addresses.
    pub(super) const SERVER_ADDR: SocketAddr =
        SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 2, 1)), 1);

    /// Creates an endpoint pair that'll run deterministically with hardcoded addresses.
    pub(super) fn seeded(seed: [u8; 32]) -> Self {
        let mut rng = StdRng::from_seed(seed);
        let mut client_seed = [0u8; 32];
        let mut server_seed = [0u8; 32];
        rng.fill_bytes(&mut client_seed);
        rng.fill_bytes(&mut server_seed);

        let mut cfg = server_config();
        let mut transport = TransportConfig::default();
        transport.deterministic_packet_numbers(true);
        cfg.transport = Arc::new(transport);

        let mut client_config = EndpointConfig::default();
        let mut server_config = EndpointConfig::default();
        client_config.rng_seed(Some(client_seed));
        server_config.rng_seed(Some(server_seed));

        let server = Endpoint::new(Arc::new(client_config), Some(Arc::new(cfg)), true);
        let client = Endpoint::new(Arc::new(server_config), None, true);

        let server_addr = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 4433);
        let client_addr = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 44433);
        let now = Instant::now();
        Self {
            server: TestEndpoint::new(server),
            client: TestEndpoint::new(client),
            epoch: now,
            time: now,
            mtu: DEFAULT_MTU,
            spins: 0,
            last_spin: false,
            congestion_experienced: false,
            rewrite_ecn: None,
            routes: BasicRouting {
                client_addr,
                server_addr,
                latency: Duration::from_millis(1),
            }
            .into(),
        }
    }

    pub(super) fn default_with_deterministic_pns() -> Self {
        let mut cfg = server_config();
        let mut transport = TransportConfig::default();
        transport.deterministic_packet_numbers(true);
        cfg.transport = Arc::new(transport);
        Self::new(Default::default(), cfg)
    }

    pub(super) fn new(endpoint_config: Arc<EndpointConfig>, server_config: ServerConfig) -> Self {
        let server = Endpoint::new(endpoint_config.clone(), Some(Arc::new(server_config)), true);
        let client = Endpoint::new(endpoint_config, None, true);

        Self::new_from_endpoint(client, server)
    }

    pub(super) fn new_from_endpoint(client: Endpoint, server: Endpoint) -> Self {
        let now = Instant::now();
        Self {
            server: TestEndpoint::new(server),
            client: TestEndpoint::new(client),
            epoch: now,
            time: now,
            mtu: DEFAULT_MTU,
            spins: 0,
            last_spin: false,
            congestion_experienced: false,
            rewrite_ecn: None,
            routes: BasicRouting {
                client_addr: Self::CLIENT_ADDR,
                server_addr: Self::SERVER_ADDR,
                latency: Duration::ZERO,
            }
            .into(),
        }
    }

    /// Returns whether the connection is not idle
    pub(super) fn step(&mut self) -> bool {
        self.blackhole_step(false, false)
    }

    /// Drive both endpoints once, optionally preventing them from receiving traffic.
    ///
    /// Returns `false` if the connection is idle after the step.
    pub(super) fn blackhole_step(
        &mut self,
        server_blackhole: bool,
        client_blackhole: bool,
    ) -> bool {
        self.drive_client();
        if server_blackhole {
            self.server.inbound.clear();
        }
        self.drive_server();
        if client_blackhole {
            self.client.inbound.clear();
        }
        if self.client.is_idle() && self.server.is_idle() {
            return false;
        }

        self.advance_time()
    }

    /// Advance time until both connections are idle
    pub(super) fn drive(&mut self) {
        while self.step() {}
    }

    /// Advance time until both connections are idle, or after 100 steps have been executed
    ///
    /// Returns true if the amount of steps exceeds the bounds, because the connections never became
    /// idle
    pub(super) fn drive_bounded(&mut self, iters: usize) -> bool {
        for _ in 0..iters {
            if !self.step() {
                return false;
            }
        }

        true
    }

    pub(super) fn drive_client(&mut self) {
        let span = info_span!("client");
        let _guard = span.enter();
        self.client.drive(self.time);
        for (packet, buffer) in self.client.outbound.drain(..) {
            let packet_size = packet_size(&packet, &buffer);
            if packet_size > self.mtu {
                info!(packet_size, "dropping packet (max size exceeded)");
                continue;
            }
            if buffer[0] & crate::packet::LONG_HEADER_FORM == 0 {
                let spin = buffer[0] & crate::packet::SPIN_BIT != 0;
                self.spins += (spin == self.last_spin) as u64;
                self.last_spin = spin;
            }
            match self.routes.route_client_to_server(self.time, &packet) {
                RoutingDecision::Deliver {
                    src,
                    dst,
                    recv_time,
                    congestion_experienced,
                } => {
                    let ecn = self.rewrite_ecn.unwrap_or_else(|| {
                        set_congestion_experienced(
                            packet.ecn,
                            self.congestion_experienced || congestion_experienced,
                        )
                    });
                    self.server.inbound.push(
                        recv_time,
                        Inbound {
                            ecn,
                            packet: buffer.as_ref().into(),
                            remote: src,
                            dst_ip: dst,
                        },
                    );
                }
                RoutingDecision::Drop => {
                    debug!(?packet.destination, "no route from client to server for packet");
                }
            }
        }
    }

    pub(super) fn drive_server(&mut self) {
        let span = info_span!("server");
        let _guard = span.enter();
        self.server.drive(self.time);
        for (packet, buffer) in self.server.outbound.drain(..) {
            let packet_size = packet_size(&packet, &buffer);
            if packet_size > self.mtu {
                info!(packet_size, "dropping packet (max size exceeded)");
                continue;
            }
            match self.routes.route_server_to_client(self.time, &packet) {
                RoutingDecision::Deliver {
                    src,
                    dst,
                    recv_time,
                    congestion_experienced,
                } => {
                    let ecn = self.rewrite_ecn.unwrap_or_else(|| {
                        set_congestion_experienced(
                            packet.ecn,
                            self.congestion_experienced || congestion_experienced,
                        )
                    });
                    self.client.inbound.push(
                        recv_time,
                        Inbound {
                            ecn,
                            packet: buffer.as_ref().into(),
                            remote: src,
                            dst_ip: dst,
                        },
                    );
                }
                RoutingDecision::Drop => {
                    debug!(?packet.destination, "no route from server to client for packet");
                }
            }
        }
    }

    pub(super) fn advance_time(&mut self) -> bool {
        let client_t = self.client.next_wakeup();
        let server_t = self.server.next_wakeup();
        match min_opt(client_t, server_t) {
            Some(t) if Some(t) == client_t => {
                if t != self.time {
                    self.time = self.time.max(t);
                    trace!("advancing to {:?} for client", self.time - self.epoch);
                }
                true
            }
            Some(t) if Some(t) == server_t => {
                if t != self.time {
                    self.time = self.time.max(t);
                    trace!("advancing to {:?} for server", self.time - self.epoch);
                }
                true
            }
            Some(_) => unreachable!(),
            None => false,
        }
    }

    pub(super) fn connect(&mut self) -> (ConnectionHandle, ConnectionHandle) {
        self.connect_with(client_config())
    }

    pub(super) fn connect_with(
        &mut self,
        config: ClientConfig,
    ) -> (ConnectionHandle, ConnectionHandle) {
        info!("connecting");
        let client_ch = self.begin_connect(config);
        self.drive();
        let server_ch = self.server.assert_accept();
        self.finish_connect(client_ch, server_ch);
        (client_ch, server_ch)
    }

    /// Like [`Self::connect_with`], but allows events not related to connection establishment.
    ///
    /// Extra events are accumulated and returned.
    pub(super) fn lax_connect_with(
        &mut self,
        config: ClientConfig,
    ) -> (ConnectionHandle, Vec<Event>, ConnectionHandle, Vec<Event>) {
        info!("connecting");
        let client_ch = self.begin_connect(config);
        self.drive();
        let server_ch = self.server.assert_accept();
        let (client_events, server_events) = self.lax_finish_connect(client_ch, server_ch);
        (client_ch, client_events, server_ch, server_events)
    }

    /// Just start connecting the client
    pub(super) fn begin_connect(&mut self, config: ClientConfig) -> ConnectionHandle {
        let span = info_span!("client");
        let _guard = span.enter();
        let (client_ch, client_conn) = self
            .client
            .connect(
                self.time,
                config,
                self.routes.public_server_addr(),
                "localhost",
            )
            .unwrap();
        self.client.connections.insert(client_ch, client_conn);
        client_ch
    }

    /// Asserts that client and server events lead to connection, allowing and accumulating
    /// unrelated events.
    ///
    /// The return type contains the client events and server events that were not related to
    /// connection establishment.
    pub(super) fn lax_finish_connect(
        &mut self,
        client_ch: ConnectionHandle,
        server_ch: ConnectionHandle,
    ) -> (Vec<Event>, Vec<Event>) {
        let client = self.client.connections.get_mut(&client_ch).unwrap();
        let server = self.server.connections.get_mut(&server_ch).unwrap();

        let mut client_events = Vec::default();
        let mut server_events = Vec::default();

        client.poll_until(
            |e| matches!(e, Event::HandshakeDataReady),
            "client HandshakeDataReady",
            &mut client_events,
        );
        client.poll_until(
            |e| matches!(e, Event::Connected),
            "client Event::Connected",
            &mut client_events,
        );
        server.poll_until(
            |e| matches!(e, Event::HandshakeDataReady),
            "server Event::HandshakeDataReady",
            &mut server_events,
        );
        server.poll_until(
            |e| matches!(e, Event::HandshakeConfirmed),
            "server Event::HandshakeConfirmed",
            &mut server_events,
        );
        server.poll_until(
            |e| matches!(e, Event::Connected),
            "server Event::Connected",
            &mut server_events,
        );
        client.poll_until(
            |e| matches!(e, Event::HandshakeConfirmed),
            "client Event::HandshakeConfirmed",
            &mut client_events,
        );
        info!("connected");

        (client_events, server_events)
    }

    /// Asserts connection events expected for a finished connection are emitted.
    pub(super) fn finish_connect(
        &mut self,
        client_ch: ConnectionHandle,
        server_ch: ConnectionHandle,
    ) {
        assert_matches!(
            self.client_conn_mut(client_ch).poll(),
            Some(Event::HandshakeDataReady)
        );
        assert_matches!(
            self.client_conn_mut(client_ch).poll(),
            Some(Event::Connected)
        );
        assert_matches!(
            self.server_conn_mut(server_ch).poll(),
            Some(Event::HandshakeDataReady)
        );
        assert_matches!(
            self.server_conn_mut(server_ch).poll(),
            Some(Event::HandshakeConfirmed)
        );
        assert_matches!(
            self.server_conn_mut(server_ch).poll(),
            Some(Event::Connected)
        );
        assert_matches!(
            self.client_conn_mut(client_ch).poll(),
            Some(Event::HandshakeConfirmed)
        );
        info!("connected");
    }

    pub(super) fn client_conn_mut(&mut self, ch: ConnectionHandle) -> &mut Connection {
        self.client.connections.get_mut(&ch).unwrap()
    }

    pub(super) fn client_streams(&mut self, ch: ConnectionHandle) -> Streams<'_> {
        self.client_conn_mut(ch).streams()
    }

    pub(super) fn client_send(&mut self, ch: ConnectionHandle, s: StreamId) -> SendStream<'_> {
        self.client_conn_mut(ch).send_stream(s)
    }

    pub(super) fn client_recv(&mut self, ch: ConnectionHandle, s: StreamId) -> RecvStream<'_> {
        self.client_conn_mut(ch).recv_stream(s)
    }

    pub(super) fn client_datagrams(&mut self, ch: ConnectionHandle) -> Datagrams<'_> {
        self.client_conn_mut(ch).datagrams()
    }

    pub(super) fn server_conn_mut(&mut self, ch: ConnectionHandle) -> &mut Connection {
        self.server.connections.get_mut(&ch).unwrap()
    }

    pub(super) fn server_streams(&mut self, ch: ConnectionHandle) -> Streams<'_> {
        self.server_conn_mut(ch).streams()
    }

    pub(super) fn server_send(&mut self, ch: ConnectionHandle, s: StreamId) -> SendStream<'_> {
        self.server_conn_mut(ch).send_stream(s)
    }

    pub(super) fn server_recv(&mut self, ch: ConnectionHandle, s: StreamId) -> RecvStream<'_> {
        self.server_conn_mut(ch).recv_stream(s)
    }

    pub(super) fn server_datagrams(&mut self, ch: ConnectionHandle) -> Datagrams<'_> {
        self.server_conn_mut(ch).datagrams()
    }
}

impl Connection {
    /// Polls events until the pattern is matched.
    ///
    /// Returns all events found before a match is found. If no event matches `pattern` it panics.
    pub(super) fn poll_until(
        &mut self,
        pattern: impl Fn(&Event) -> bool,
        label: &'static str,
        non_matching: &mut Vec<Event>,
    ) {
        while let Some(event) = self.poll() {
            if pattern(&event) {
                return;
            } else {
                non_matching.push(event);
            }
        }

        panic!("{label} not found");
    }

    /// Polls events until None, accumulating those that match `pattern`.
    pub(super) fn poll_until_none(
        &mut self,
        pattern: impl Fn(&Event) -> bool,
        matching: &mut Vec<Event>,
    ) {
        while let Some(event) = self.poll() {
            if pattern(&event) {
                matching.push(event);
            }
        }
    }
}

/// A builder for [`ConnPair`], because there are too many with_* methods.
///
/// Long-term we should probably aim to remove all the other constructors.
#[derive(derive_more::Debug)]
pub(super) struct ConnPairBuilder {
    latency: Option<Duration>,
    mtu: Option<usize>,
    pub(super) server_transport_cfg: TransportConfig,
    pub(super) client_transport_cfg: TransportConfig,
    pub(super) server_endpoint_cfg: EndpointConfig,
    pub(super) client_endpoint_cfg: EndpointConfig,
    server_cfg: Option<ServerConfig>,
    #[debug(skip)]
    server_crypto: Option<QuicServerConfig>,
    #[debug(skip)]
    client_crypto: Option<QuicClientConfig>,
    routes: Option<Routing>,
    key_updates: bool,
}

impl Default for ConnPairBuilder {
    fn default() -> Self {
        #[allow(unused_mut)]
        let mut transport_cfg = TransportConfig {
            // Assume a low-latency connection so pacing doesn't interfere with the test
            initial_rtt: Duration::from_millis(10),
            mtu_discovery_config: None,
            ..Default::default()
        };
        #[cfg(feature = "qlog")]
        transport_cfg.qlog_from_env("test");
        Self {
            latency: None,
            mtu: None,
            server_transport_cfg: transport_cfg.clone(),
            client_transport_cfg: transport_cfg,
            server_endpoint_cfg: Default::default(),
            client_endpoint_cfg: Default::default(),
            server_cfg: None,
            server_crypto: None,
            client_crypto: None,
            routes: None,
            key_updates: false,
        }
    }
}

impl ConnPairBuilder {
    /// Sets the one-way latency between the test endpoints.
    pub(super) fn with_latency(mut self, latency: Duration) -> Self {
        self.latency = Some(latency);
        self
    }

    /// Sets the MTU between the test endpoints.
    pub(super) fn with_mtu(mut self, mtu: usize) -> Self {
        self.mtu = Some(mtu);
        self
    }

    /// Sets a [`TransportConfig`] for both the client and server.
    pub(super) fn with_transport_cfg(mut self, cfg: TransportConfig) -> Self {
        self.server_transport_cfg = cfg.clone();
        self.client_transport_cfg = cfg;
        self
    }

    /// Enables automatic key updates.
    ///
    /// By default a built pair pins the first key phase out of reach, so that a test cannot be
    /// interrupted by an autonomous key update it never asked for. Tests about key updates
    /// themselves, or about what an update does to timers and paths, should call this. Peer
    /// initiated and forced updates (`Self::force_key_update`) work either way.
    pub(super) fn with_key_update(mut self) -> Self {
        self.key_updates = true;
        self
    }

    /// Enables multipath.
    pub(super) fn enable_multipath(mut self) -> Self {
        self.server_transport_cfg
            .max_concurrent_multipath_paths(MAX_MULTIPATH_PATHS);
        self.client_transport_cfg
            .max_concurrent_multipath_paths(MAX_MULTIPATH_PATHS);
        self
    }

    /// Enables MTU discovery.
    ///
    /// Most tests don't need MTU discovery and this adds more packets that flow between the
    /// pairs, polluting the logs from what is relevant.
    pub(super) fn enable_mtud(mut self) -> Self {
        self.server_transport_cfg
            .mtu_discovery_config(Some(MtuDiscoveryConfig::default()));
        self.client_transport_cfg
            .mtu_discovery_config(Some(MtuDiscoveryConfig::default()));
        self
    }

    /// Sets an [`EndpointConfig`] for only the server.
    pub(super) fn with_server_endpoint_cfg(mut self, cfg: EndpointConfig) -> Self {
        self.server_endpoint_cfg = cfg;
        self
    }

    /// Sets the [`Routing`] to use.
    pub(super) fn with_routes(mut self, routes: impl Into<Routing>) -> Self {
        self.routes = Some(routes.into());
        self
    }

    /// Enables QNT.
    pub(super) fn enable_nat_traversal(mut self) -> Self {
        self.server_transport_cfg
            .max_remote_nat_traversal_addresses(MAX_QNT_ADDRS);
        self.client_transport_cfg
            .max_remote_nat_traversal_addresses(MAX_QNT_ADDRS);
        self
    }

    /// Sets an explicit [`ServerConfig`].
    ///
    /// Note this means the [`Self::server_transport_cfg`] will be unused.
    pub(super) fn with_server_cfg(mut self, cfg: ServerConfig) -> Self {
        self.server_cfg = Some(cfg);
        self
    }

    /// Sets the server's TLS configuration.
    pub(super) fn with_server_crypto(mut self, crypto: QuicServerConfig) -> Self {
        self.server_crypto = Some(crypto);
        self
    }

    /// Sets the client's TLS configuration.
    pub(super) fn with_client_crypto(mut self, crypto: QuicClientConfig) -> Self {
        self.client_crypto = Some(crypto);
        self
    }

    /// Builds an unconnected [`Pair`] and corresponding [`ClientConfig`].
    ///
    /// This is useful if you want to construct a [`ConnPair`] while manually controlling
    /// the connection establishment. Otherwise [`Self::connect`] should be used.
    pub(super) fn build_pair(self) -> (Pair, ClientConfig) {
        let Self {
            latency,
            mtu,
            mut server_transport_cfg,
            mut client_transport_cfg,
            server_endpoint_cfg,
            client_endpoint_cfg,
            server_cfg,
            server_crypto,
            client_crypto,
            routes,
            key_updates,
        } = self;

        if !key_updates {
            client_transport_cfg.initial_key_phase_size(Some(u64::MAX));
            server_transport_cfg.initial_key_phase_size(Some(u64::MAX));
        }

        let mut server_cfg = server_cfg.unwrap_or(ServerConfig {
            transport: Arc::new(server_transport_cfg),
            ..server_config()
        });
        if let Some(crypto) = server_crypto {
            server_cfg.crypto = Arc::new(crypto);
        }
        let mut client_cfg = ClientConfig {
            transport: Arc::new(client_transport_cfg),
            ..client_config()
        };
        if let Some(crypto) = client_crypto {
            client_cfg.crypto = Arc::new(crypto);
        }

        let server = Endpoint::new(
            Arc::new(server_endpoint_cfg),
            Some(Arc::new(server_cfg)),
            true,
        );
        let client = Endpoint::new(Arc::new(client_endpoint_cfg), None, true);
        let mut pair = Pair::new_from_endpoint(client, server);

        if let Some(latency) = latency {
            pair.routes.set_latency(latency);
        }
        if let Some(mtu) = mtu {
            pair.mtu = mtu;
        }
        if let Some(routes) = routes {
            pair.routes = routes;
        }

        (pair, client_cfg)
    }

    /// Builds the [`ConnPair`] and connects the two endpoints.
    pub(super) fn connect(self) -> ConnPair {
        let (pair, client_cfg) = self.build_pair();
        ConnPair::connect_with(pair, client_cfg)
    }

    /// Builds the [`ConnPair`] and connects the two endpoints, accumulating events emitted by both
    /// endpoints that are not related to connection establishment.
    pub(super) fn lax_connect(self) -> (ConnPair, Vec<Event>, Vec<Event>) {
        let (pair, client_cfg) = self.build_pair();
        ConnPair::lax_connect_with(pair, client_cfg)
    }
}

/// Wrapper to a [`Pair`] which keeps handles to the client and server connections.
#[derive(derive_more::Deref, derive_more::DerefMut)]
pub(super) struct ConnPair {
    #[deref]
    #[deref_mut]
    pair: Pair,
    client_ch: ConnectionHandle,
    server_ch: ConnectionHandle,
}

impl Default for ConnPair {
    /// Uses the defaults from [`ConnPairBuilder`].
    fn default() -> Self {
        Self::builder().connect()
    }
}

#[allow(dead_code)]
impl ConnPair {
    pub(super) fn builder() -> ConnPairBuilder {
        Default::default()
    }

    pub(super) fn new(
        pair: Pair,
        client_ch: ConnectionHandle,
        server_ch: ConnectionHandle,
    ) -> Self {
        Self {
            pair,
            client_ch,
            server_ch,
        }
    }

    fn connect_with(mut pair: Pair, client_cfg: ClientConfig) -> Self {
        let (client_ch, server_ch) = pair.connect_with(client_cfg);
        Self {
            pair,
            client_ch,
            server_ch,
        }
    }

    /// Creates the [`ConnPair`] allowing events not related to connection establishment.
    ///
    /// These events are returned along the [`ConnPair`].
    fn lax_connect_with(
        mut pair: Pair,
        client_cfg: ClientConfig,
    ) -> (Self, Vec<Event>, Vec<Event>) {
        let (client_ch, client_events, server_ch, server_events) =
            pair.lax_connect_with(client_cfg);
        (
            Self {
                pair,
                client_ch,
                server_ch,
            },
            client_events,
            server_events,
        )
    }

    pub(super) fn conn(&self, side: Side) -> &Connection {
        match side {
            Side::Client => self.pair.client.connections.get(&self.client_ch).unwrap(),
            Side::Server => self.pair.server.connections.get(&self.server_ch).unwrap(),
        }
    }

    pub(super) fn conn_mut(&mut self, side: Side) -> &mut Connection {
        match side {
            Side::Client => self
                .pair
                .client
                .connections
                .get_mut(&self.client_ch)
                .unwrap(),
            Side::Server => self
                .pair
                .server
                .connections
                .get_mut(&self.server_ch)
                .unwrap(),
        }
    }

    pub(super) fn poll_timeout(&mut self, side: Side) -> Option<Instant> {
        self.conn_mut(side).poll_timeout()
    }

    /// Advances virtual time and drives both endpoints until `timer` fires on `side`.
    ///
    /// [`Self::drive`] refuses to step past a point where the only timers still pending
    /// are idle timers (see `Connection::is_idle`), so it cannot be used to reach an idle
    /// timeout: the timeout is exactly what `is_idle` discounts. This loop keeps stepping
    /// to each next wakeup until `timer` is no longer armed.
    ///
    /// Note that timers fire in `drive_client`/`drive_server`, not in `advance_time`, so
    /// every step has to drive both endpoints. A timer that is *cancelled* rather than
    /// fired also ends the loop; callers should still assert on the event they expect, so
    /// that a cancellation fails loudly instead of passing silently.
    ///
    /// Each step advances the clock *before* driving, so packets that must be sent at the
    /// current time have to be driven out by a preceding [`Self::drive`]; otherwise they
    /// are queued until after the first step.
    ///
    /// Panics if the timer is still armed after 1024 steps.
    #[track_caller]
    pub(super) fn drive_until_timer(&mut self, side: Side, timer: Timer) {
        let mut steps = 0;
        while self.conn(side).timer_pending(timer).is_some() {
            // If `timer` is armed, this endpoint has a wakeup scheduled, so the advance
            // cannot run out of timers.
            assert!(
                self.advance_time(),
                "{timer:?} is armed but no endpoint has a wakeup scheduled"
            );
            self.drive_client();
            self.drive_server();
            steps += 1;
            assert!(steps < 1024, "{timer:?} still armed after {steps} steps");
        }
    }

    pub(super) fn poll(&mut self, side: Side) -> Option<Event> {
        self.conn_mut(side).poll()
    }

    pub(super) fn poll_endpoint_events(&mut self, side: Side) -> Option<EndpointEvent> {
        self.conn_mut(side).poll_endpoint_events()
    }

    pub(super) fn streams(&mut self, side: Side) -> Streams<'_> {
        self.conn_mut(side).streams()
    }

    pub(super) fn recv_stream(&mut self, side: Side, id: StreamId) -> RecvStream<'_> {
        self.conn_mut(side).recv_stream(id)
    }

    pub(super) fn send_stream(&mut self, side: Side, id: StreamId) -> SendStream<'_> {
        self.conn_mut(side).send_stream(id)
    }

    pub(super) fn open_path_ensure(
        &mut self,
        side: Side,
        network_path: FourTuple,
        initial_status: PathStatus,
    ) -> Result<(PathId, bool), PathError> {
        let now = self.pair.time;
        self.conn_mut(side)
            .open_path_ensure(network_path, initial_status, now)
    }

    pub(super) fn open_path(
        &mut self,
        side: Side,
        network_path: FourTuple,
        initial_status: PathStatus,
    ) -> Result<PathId, PathError> {
        let now = self.pair.time;
        self.conn_mut(side)
            .open_path(network_path, initial_status, now)
    }

    pub(super) fn close_path(
        &mut self,
        side: Side,
        path_id: PathId,
        error_code: VarInt,
    ) -> Result<(), ClosePathError> {
        let now = self.pair.time;
        self.conn_mut(side).close_path(now, path_id, error_code)
    }

    /// Simulate receiving a remote PATH_ABANDON for the last path.
    ///
    /// This bypasses the local LastOpenPath guard. In real usage this happens
    /// when a remote peer (possibly a different implementation) sends
    /// PATH_ABANDON for the last shared path.
    #[track_caller]
    pub(super) fn force_remote_abandon(&mut self, side: Side, path_id: PathId) {
        let now = self.pair.time;
        self.conn_mut(side)
            .close_path_inner(
                now,
                path_id,
                PathAbandonReason::RemoteAbandoned {
                    error_code: 0u8.into(),
                },
            )
            .expect("remote abandon should succeed for last path");
    }

    pub(super) fn paths(&self, side: Side) -> Vec<PathId> {
        self.conn(side).paths()
    }

    pub(super) fn path_status(
        &self,
        side: Side,
        path_id: PathId,
    ) -> Result<PathStatus, ClosedPath> {
        self.conn(side).path_status(path_id)
    }

    pub(super) fn network_path(
        &self,
        side: Side,
        path_id: PathId,
    ) -> Result<FourTuple, ClosedPath> {
        self.conn(side).network_path(path_id)
    }

    pub(super) fn set_path_status(
        &mut self,
        side: Side,
        path_id: PathId,
        status: PathStatus,
    ) -> Result<PathStatus, SetPathStatusError> {
        self.conn_mut(side).set_path_status(path_id, status)
    }

    pub(super) fn remote_path_status(&self, side: Side, path_id: PathId) -> Option<PathStatus> {
        self.conn(side).remote_path_status(path_id)
    }

    pub(super) fn set_path_max_idle_timeout(
        &mut self,
        side: Side,
        path_id: PathId,
        timeout: Option<Duration>,
    ) -> Result<Option<Duration>, ClosedPath> {
        let now = self.pair.time;
        self.conn_mut(side)
            .set_path_max_idle_timeout(now, path_id, timeout)
    }

    pub(super) fn set_path_keep_alive_interval(
        &mut self,
        side: Side,
        path_id: PathId,
        interval: Option<Duration>,
    ) -> Result<Option<Duration>, ClosedPath> {
        self.conn_mut(side)
            .set_path_keep_alive_interval(path_id, interval)
    }

    pub(super) fn poll_transmit(
        &mut self,
        side: Side,
        max_datagrams: NonZeroUsize,
        buf: &mut Vec<u8>,
    ) -> Option<Transmit> {
        let now = self.pair.time;
        self.conn_mut(side).poll_transmit(now, max_datagrams, buf)
    }

    pub(super) fn handle_event(&mut self, side: Side, event: ConnectionEvent) {
        self.conn_mut(side).handle_event(event)
    }

    pub(super) fn handle_timeout(&mut self, side: Side, now: Instant) {
        self.conn_mut(side).handle_timeout(now)
    }

    pub(super) fn close(&mut self, side: Side, error_code: u32, reason: &[u8]) {
        let now = self.pair.time;
        self.conn_mut(side)
            .close(now, error_code.into(), Bytes::copy_from_slice(reason))
    }

    pub(super) fn datagrams(&mut self, side: Side) -> Datagrams<'_> {
        self.conn_mut(side).datagrams()
    }

    pub(super) fn stats(&mut self, side: Side) -> ConnectionStats {
        self.conn_mut(side).stats()
    }

    pub(super) fn path_stats(&mut self, side: Side, path_id: PathId) -> Option<PathStats> {
        self.conn_mut(side).path_stats(path_id)
    }

    pub(super) fn ping(&mut self, side: Side) {
        self.conn_mut(side).ping()
    }

    pub(super) fn ping_path(&mut self, side: Side, path: PathId) -> Result<(), ClosedPath> {
        self.conn_mut(side).ping_path(path)
    }

    pub(super) fn force_key_update(&mut self, side: Side) {
        self.conn_mut(side).force_key_update()
    }

    pub(super) fn crypto_session(&self, side: Side) -> &dyn crate::crypto::Session {
        self.conn(side).crypto_session()
    }

    pub(super) fn is_handshaking(&self, side: Side) -> bool {
        self.conn(side).is_handshaking()
    }

    pub(super) fn is_closed(&self, side: Side) -> bool {
        self.conn(side).is_closed()
    }

    pub(super) fn is_drained(&self, side: Side) -> bool {
        self.conn(side).is_drained()
    }

    pub(super) fn accepted_0rtt(&self, side: Side) -> bool {
        self.conn(side).accepted_0rtt()
    }

    pub(super) fn has_0rtt(&self, side: Side) -> bool {
        self.conn(side).has_0rtt()
    }

    pub(super) fn has_pending_retransmits(&self, side: Side) -> bool {
        self.conn(side).has_pending_retransmits()
    }

    pub(super) fn path_observed_address(
        &self,
        side: Side,
        path_id: PathId,
    ) -> Result<Option<SocketAddr>, ClosedPath> {
        self.conn(side).path_observed_address(path_id)
    }

    pub(super) fn rtt(&self, side: Side, path_id: PathId) -> Option<Duration> {
        self.conn(side).rtt(path_id)
    }

    pub(super) fn congestion_state(&self, side: Side, path_id: PathId) -> Option<&dyn Controller> {
        self.conn(side).congestion_state(path_id)
    }

    pub(super) fn set_max_concurrent_streams(&mut self, side: Side, dir: Dir, count: VarInt) {
        self.conn_mut(side).set_max_concurrent_streams(dir, count)
    }

    #[track_caller]
    pub(super) fn set_max_concurrent_paths(
        &mut self,
        side: Side,
        count: u32,
    ) -> Result<(), MultipathNotNegotiated> {
        let now = self.pair.time;
        let count = NonZeroU32::new(count).unwrap();
        self.conn_mut(side).set_max_concurrent_paths(now, count)
    }

    pub(super) fn max_concurrent_streams(&self, side: Side, dir: Dir) -> u64 {
        self.conn(side).max_concurrent_streams(dir)
    }

    pub(super) fn set_send_window(&mut self, side: Side, send_window: u64) {
        self.conn_mut(side).set_send_window(send_window)
    }

    pub(super) fn set_receive_window(&mut self, side: Side, receive_window: VarInt) {
        self.conn_mut(side).set_receive_window(receive_window)
    }

    #[track_caller]
    pub(super) fn reorder_inbound(&mut self, side: Side) {
        let inbound = match side {
            Side::Client => &mut self.pair.client.inbound,
            Side::Server => &mut self.pair.server.inbound,
        };
        inbound.reorder();
    }

    pub(super) fn is_multipath_negotiated(&self, side: Side) -> bool {
        self.conn(side).is_multipath_negotiated()
    }

    pub(super) fn current_mtu(&self, side: Side) -> u16 {
        self.conn(side).current_mtu()
    }

    pub(super) fn add_nat_traversal_address(
        &mut self,
        side: Side,
        address: SocketAddr,
    ) -> Result<(), n0_nat_traversal::Error> {
        self.conn_mut(side).add_nat_traversal_address(address)
    }

    pub(super) fn remove_nat_traversal_address(
        &mut self,
        side: Side,
        address: SocketAddr,
    ) -> Result<(), n0_nat_traversal::Error> {
        self.conn_mut(side).remove_nat_traversal_address(address)
    }

    pub(super) fn get_local_nat_traversal_addresses(
        &self,
        side: Side,
    ) -> Result<Vec<SocketAddr>, n0_nat_traversal::Error> {
        self.conn(side).get_local_nat_traversal_addresses()
    }

    pub(super) fn get_remote_nat_traversal_addresses(
        &self,
        side: Side,
    ) -> Result<Vec<SocketAddr>, n0_nat_traversal::Error> {
        self.conn(side).get_remote_nat_traversal_addresses()
    }

    pub(super) fn initiate_nat_traversal_round(
        &mut self,
        side: Side,
    ) -> Result<Vec<SocketAddr>, n0_nat_traversal::Error> {
        let now = self.pair.time;
        self.conn_mut(side).initiate_nat_traversal_round(now)
    }

    pub(crate) fn handle_network_change(
        &mut self,
        side: Side,
        hint: Option<&dyn NetworkChangeHint>,
    ) {
        let now = self.pair.time;
        self.conn_mut(side).handle_network_change(hint, now);
    }

    pub(super) fn is_draining(&self, side: Side) -> bool {
        match side {
            Side::Client => self.client.draining_connections.contains(&self.client_ch),
            Side::Server => self.server.draining_connections.contains(&self.server_ch),
        }
    }
}

impl Default for Pair {
    fn default() -> Self {
        Self::new(Default::default(), server_config())
    }
}

#[derive(derive_more::Debug)]
pub(super) struct TestEndpoint {
    pub(super) endpoint: Endpoint,
    timeout: Option<Instant>,
    pub(super) outbound: VecDeque<(Transmit, Bytes)>,
    delayed: VecDeque<(Transmit, Bytes)>,
    /// Inbound packets, ordered by the time at which they become receivable.
    pub(super) inbound: InboundQueue,
    pub(super) accepted: Option<Result<ConnectionHandle, ConnectionError>>,
    pub(super) connections: HashMap<ConnectionHandle, Connection>,
    pub(super) draining_connections: HashSet<ConnectionHandle>,
    pub(super) conn_events: HashMap<ConnectionHandle, VecDeque<ConnectionEvent>>,
    pub(super) captured_packets: Vec<Vec<u8>>,
    pub(super) capture_inbound_packets: bool,
    #[debug("handle_incoming")]
    pub(super) handle_incoming: Box<dyn FnMut(&Incoming) -> IncomingConnectionBehavior>,
    pub(super) waiting_incoming: Vec<Incoming>,
}

#[derive(Debug, Clone)]
pub(super) struct Inbound {
    pub(super) ecn: Option<EcnCodepoint>,
    pub(super) packet: BytesMut,
    pub(super) remote: SocketAddr,
    pub(super) dst_ip: Option<IpAddr>,
}

/// A queue of inbound packets ordered by their `recv_time`.
///
/// We use a sequence number to turn the BTreeMap into essentially a
/// multimap.
#[derive(Debug)]
pub(super) struct InboundQueue {
    inner: BTreeMap<(Instant, u64), Inbound>,
    next_seq: u64,
}

impl InboundQueue {
    pub(super) fn new() -> Self {
        Self {
            inner: BTreeMap::new(),
            next_seq: 0,
        }
    }

    pub(super) fn push(&mut self, recv_time: Instant, inbound: Inbound) {
        let key = (recv_time, self.next_seq);
        self.next_seq += 1;
        self.inner.insert(key, inbound);
    }

    pub(super) fn pop_first(&mut self) -> Option<(Instant, Inbound)> {
        self.inner.pop_first().map(|((t, _), v)| (t, v))
    }

    pub(super) fn pop_last(&mut self) -> Option<(Instant, Inbound)> {
        self.inner.pop_last().map(|((t, _), v)| (t, v))
    }

    /// Returns the first packet that's due to be received.
    pub(super) fn pop_due(&mut self, now: Instant) -> Option<(Instant, Inbound)> {
        if self
            .inner
            .first_key_value()
            .is_some_and(|(&(t, _), _)| t <= now)
        {
            let ((t, _), v) = self.inner.pop_first()?;
            Some((t, v))
        } else {
            None
        }
    }

    pub(super) fn next_recv_time(&self) -> Option<Instant> {
        self.inner.first_key_value().map(|(&(t, _), _)| t)
    }

    pub(super) fn len(&self) -> usize {
        self.inner.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub(super) fn clear(&mut self) {
        self.inner.clear()
    }

    /// Drains all packets, yielding each with its `recv_time`.
    pub(super) fn drain(&mut self) -> impl Iterator<Item = (Instant, Inbound)> {
        mem::take(&mut self.inner)
            .into_iter()
            .map(|((t, _), v)| (t, v))
    }

    /// Swaps the `recv_time` of the earlierst and latest packets.
    ///
    /// Helps to simulate packet reordering.
    pub(super) fn reorder(&mut self) {
        let Some((first_t, first)) = self.pop_first() else {
            return;
        };
        let Some((last_t, last)) = self.pop_last() else {
            self.push(first_t, first);
            return;
        };
        self.push(last_t, first);
        self.push(first_t, last);
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&Instant, &Inbound)> {
        self.inner.iter().map(|((t, _), v)| (t, v))
    }
}

impl core::ops::Index<usize> for InboundQueue {
    type Output = Inbound;
    fn index(&self, index: usize) -> &Inbound {
        self.inner
            .values()
            .nth(index)
            .expect("inbound index out of bounds")
    }
}

impl Default for InboundQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Copy, Clone)]
pub(super) enum IncomingConnectionBehavior {
    Accept,
    Reject,
    Retry,
    Wait,
}

pub(super) fn validate_incoming(incoming: &Incoming) -> IncomingConnectionBehavior {
    if incoming.remote_address_validated() {
        IncomingConnectionBehavior::Accept
    } else {
        IncomingConnectionBehavior::Retry
    }
}

impl TestEndpoint {
    fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            timeout: None,
            outbound: VecDeque::new(),
            delayed: VecDeque::new(),
            inbound: InboundQueue::new(),
            accepted: None,
            connections: HashMap::default(),
            draining_connections: HashSet::default(),
            conn_events: HashMap::default(),
            captured_packets: Vec::new(),
            capture_inbound_packets: false,
            handle_incoming: Box::new(|_| IncomingConnectionBehavior::Accept),
            waiting_incoming: Vec::new(),
        }
    }

    pub(super) fn drive(&mut self, now: Instant) {
        self.drive_incoming(now);
        self.drive_outgoing(now);
    }

    pub(super) fn drive_incoming(&mut self, now: Instant) {
        let buffer_size = self.endpoint.config().get_max_udp_payload_size() as usize;
        let mut buf = Vec::with_capacity(buffer_size);

        while let Some((recv_time, inbound)) = self.inbound.pop_due(now) {
            let Inbound {
                ecn,
                packet,
                remote,
                dst_ip,
            } = inbound;
            let network_path = FourTuple {
                remote,
                local_ip: dst_ip,
            };
            if let Some(event) =
                self.endpoint
                    .handle(recv_time, network_path, ecn, packet, &mut buf)
            {
                match event {
                    DatagramEvent::NewConnection(incoming) => {
                        match (self.handle_incoming)(&incoming) {
                            IncomingConnectionBehavior::Accept => {
                                let _ = self.try_accept(incoming, now);
                            }
                            IncomingConnectionBehavior::Reject => {
                                self.reject(incoming);
                            }
                            IncomingConnectionBehavior::Retry => {
                                self.retry(incoming);
                            }
                            IncomingConnectionBehavior::Wait => {
                                self.waiting_incoming.push(incoming);
                            }
                        }
                    }
                    DatagramEvent::ConnectionEvent(ch, event) => {
                        if self.capture_inbound_packets {
                            let packet = self.connections[&ch].decode_packet(&event);
                            self.captured_packets.extend(packet);
                        }

                        self.conn_events.entry(ch).or_default().push_back(event);
                    }
                    DatagramEvent::Response(transmit) => {
                        let size = transmit.size;
                        self.outbound.extend(split_transmit(transmit, &buf[..size]));
                        buf.clear();
                    }
                }
            }
        }
    }

    pub(super) fn drive_outgoing(&mut self, now: Instant) {
        let buffer_size = self.endpoint.config().get_max_udp_payload_size() as usize;
        let mut buf = Vec::with_capacity(buffer_size);

        loop {
            let mut endpoint_events: Vec<(ConnectionHandle, EndpointEvent)> = vec![];
            for (ch, conn) in self.connections.iter_mut() {
                if self.timeout.is_some_and(|x| x <= now) {
                    self.timeout = None;
                    conn.handle_timeout(now);
                }

                for (_, mut events) in self.conn_events.drain() {
                    for event in events.drain(..) {
                        conn.handle_event(event);
                    }
                }

                while let Some(event) = conn.poll_endpoint_events() {
                    endpoint_events.push((*ch, event));
                }
                while let Some(transmit) = conn.poll_transmit(now, MAX_DATAGRAMS, &mut buf) {
                    let size = transmit.size;
                    self.outbound.extend(split_transmit(transmit, &buf[..size]));
                    buf.clear();
                }
                self.timeout = conn.poll_timeout();
            }

            if endpoint_events.is_empty() {
                break;
            }

            for (ch, event) in endpoint_events {
                if event.is_draining() {
                    self.draining_connections.insert(ch);
                }
                if let Some(event) = self.handle_event(ch, event)
                    && let Some(conn) = self.connections.get_mut(&ch)
                {
                    conn.handle_event(event);
                }
            }
        }
    }

    pub(super) fn next_wakeup(&self) -> Option<Instant> {
        let next_inbound = self.inbound.next_recv_time();
        min_opt(self.timeout, next_inbound)
    }

    pub(super) fn is_idle(&self) -> bool {
        self.connections.values().all(|x| x.is_idle())
    }

    pub(super) fn delay_outbound(&mut self) {
        assert!(self.delayed.is_empty());
        mem::swap(&mut self.delayed, &mut self.outbound);
    }

    pub(super) fn finish_delay(&mut self) {
        self.outbound.extend(self.delayed.drain(..));
    }

    pub(super) fn try_accept(
        &mut self,
        incoming: Incoming,
        now: Instant,
    ) -> Result<ConnectionHandle, ConnectionError> {
        let mut buf = Vec::new();
        match self.endpoint.accept(incoming, now, &mut buf, None) {
            Ok((ch, conn)) => {
                self.connections.insert(ch, conn);
                self.accepted = Some(Ok(ch));
                Ok(ch)
            }
            Err(error) => {
                if let Some(transmit) = error.response {
                    let size = transmit.size;
                    self.outbound.extend(split_transmit(transmit, &buf[..size]));
                }
                self.accepted = Some(Err(error.cause.clone()));
                Err(error.cause)
            }
        }
    }

    pub(super) fn retry(&mut self, incoming: Incoming) {
        let mut buf = Vec::new();
        let transmit = self.endpoint.retry(incoming, &mut buf).unwrap();
        let size = transmit.size;
        self.outbound.extend(split_transmit(transmit, &buf[..size]));
    }

    pub(super) fn reject(&mut self, incoming: Incoming) {
        let mut buf = Vec::new();
        let transmit = self.endpoint.refuse(incoming, &mut buf);
        let size = transmit.size;
        self.outbound.extend(split_transmit(transmit, &buf[..size]));
    }

    #[track_caller]
    pub(super) fn assert_accept(&mut self) -> ConnectionHandle {
        self.accepted
            .take()
            .expect("server didn't try connecting")
            .expect("server experienced error connecting")
    }

    #[track_caller]
    pub(super) fn assert_no_accept(&self) {
        assert!(self.accepted.is_none(), "server did unexpectedly connect")
    }
}

impl core::ops::Deref for TestEndpoint {
    type Target = Endpoint;
    fn deref(&self) -> &Endpoint {
        &self.endpoint
    }
}

impl core::ops::DerefMut for TestEndpoint {
    fn deref_mut(&mut self) -> &mut Endpoint {
        &mut self.endpoint
    }
}

pub(crate) fn subscribe() -> tracing::subscriber::DefaultGuard {
    let builder = tracing_subscriber::FmtSubscriber::builder()
        .with_env_filter(
            tracing_subscriber::EnvFilter::builder()
                .with_default_directive(tracing::Level::TRACE.into())
                .from_env_lossy(),
        )
        .without_time()
        .with_line_number(true)
        .with_writer(|| TestWriter);
    tracing::subscriber::set_default(builder.finish())
}

struct TestWriter;

impl Write for TestWriter {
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

pub(super) fn server_config() -> ServerConfig {
    let mut config = ServerConfig::with_crypto(Arc::new(server_crypto()));
    if !cfg!(feature = "bloom") {
        config
            .validation_token
            .sent(2)
            .log(Arc::new(SimpleTokenLog::default()));
    }
    config
}

pub(super) fn server_config_with_cert(
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> ServerConfig {
    let mut config = ServerConfig::with_crypto(Arc::new(server_crypto_with_cert(cert, key)));
    config
        .validation_token
        .sent(2)
        .log(Arc::new(SimpleTokenLog::default()));
    config
}

pub(super) fn server_crypto() -> QuicServerConfig {
    server_crypto_inner(None, None)
}

pub(super) fn server_crypto_with_alpn(alpn: Vec<Vec<u8>>) -> QuicServerConfig {
    server_crypto_inner(None, Some(alpn))
}

pub(super) fn server_crypto_with_cert(
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> QuicServerConfig {
    server_crypto_inner(Some((cert, key)), None)
}

fn server_crypto_inner(
    identity: Option<(CertificateDer<'static>, PrivateKeyDer<'static>)>,
    alpn: Option<Vec<Vec<u8>>>,
) -> QuicServerConfig {
    let (cert, key) = identity.unwrap_or_else(|| {
        (
            CERTIFIED_KEY.cert.der().clone(),
            PrivateKeyDer::Pkcs8(CERTIFIED_KEY.signing_key.serialize_der().into()),
        )
    });

    let mut config = QuicServerConfig::inner(vec![cert], key).unwrap();
    if let Some(alpn) = alpn {
        config.alpn_protocols = alpn;
    }

    config.try_into().unwrap()
}

pub(super) fn client_config() -> ClientConfig {
    ClientConfig::new(Arc::new(client_crypto()))
}

pub(super) fn client_config_with_deterministic_pns() -> ClientConfig {
    let mut cfg = ClientConfig::new(Arc::new(client_crypto()));
    let mut transport = TransportConfig::default();
    transport.deterministic_packet_numbers(true);
    cfg.transport = Arc::new(transport);
    cfg
}

pub(super) fn client_config_with_certs(certs: Vec<CertificateDer<'static>>) -> ClientConfig {
    ClientConfig::new(Arc::new(client_crypto_inner(Some(certs), None)))
}

pub(super) fn client_crypto() -> QuicClientConfig {
    client_crypto_inner(None, None)
}

pub(super) fn client_crypto_with_alpn(protocols: Vec<Vec<u8>>) -> QuicClientConfig {
    client_crypto_inner(None, Some(protocols))
}

fn client_crypto_inner(
    certs: Option<Vec<CertificateDer<'static>>>,
    alpn: Option<Vec<Vec<u8>>>,
) -> QuicClientConfig {
    let mut roots = rustls::RootCertStore::empty();
    for cert in certs.unwrap_or_else(|| vec![CERTIFIED_KEY.cert.der().clone()]) {
        roots.add(cert).unwrap();
    }

    let mut inner = QuicClientConfig::inner(
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), configured_provider())
            .build()
            .unwrap(),
    );
    inner.key_log = Arc::new(KeyLogFile::new());
    if let Some(alpn) = alpn {
        inner.alpn_protocols = alpn;
    }

    inner.try_into().unwrap()
}

pub(super) fn min_opt<T: Ord>(x: Option<T>, y: Option<T>) -> Option<T> {
    match (x, y) {
        (Some(x), Some(y)) => Some(cmp::min(x, y)),
        (Some(x), _) => Some(x),
        (_, Some(y)) => Some(y),
        _ => None,
    }
}

/// The maximum of datagrams TestEndpoint will produce via `poll_transmit`
const MAX_DATAGRAMS: NonZeroUsize = NonZeroUsize::new(10).expect("known");

fn split_transmit(transmit: Transmit, buffer: &[u8]) -> Vec<(Transmit, Bytes)> {
    let mut buffer = Bytes::copy_from_slice(buffer);
    let Some(segment_size) = transmit.segment_size else {
        return vec![(transmit, buffer)];
    };

    let mut transmits = Vec::new();
    while !buffer.is_empty() {
        let end = segment_size.min(buffer.len());

        let contents = buffer.split_to(end);
        transmits.push((
            Transmit {
                destination: transmit.destination,
                size: contents.len(),
                ecn: transmit.ecn,
                segment_size: None,
                src_ip: transmit.src_ip,
            },
            contents,
        ));
    }

    transmits
}

fn packet_size(transmit: &Transmit, buffer: &Bytes) -> usize {
    if transmit.segment_size.is_some() {
        panic!("This transmit is meant to be split into multiple packets!");
    }

    buffer.len()
}

fn set_congestion_experienced(
    x: Option<EcnCodepoint>,
    congestion_experienced: bool,
) -> Option<EcnCodepoint> {
    x.map(|codepoint| match congestion_experienced {
        true => EcnCodepoint::Ce,
        false => codepoint,
    })
}

pub(crate) static CERTIFIED_KEY: LazyLock<rcgen::CertifiedKey<rcgen::KeyPair>> =
    LazyLock::new(|| rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap());

#[derive(Default)]
struct SimpleTokenLog(Mutex<HashSet<u128>>);

impl TokenLog for SimpleTokenLog {
    fn check_and_insert(
        &self,
        nonce: u128,
        _issued: SystemTime,
        _lifetime: Duration,
    ) -> Result<(), TokenReuseError> {
        if self.0.lock().unwrap().insert(nonce) {
            Ok(())
        } else {
            Err(TokenReuseError)
        }
    }
}

#[derive(Debug)]
pub(super) enum Routing {
    Basic(BasicRouting),
    SimpleFirewall(SimpleFirewallRouting),
    ManyToMany(ManyToManyRouting),
    BwLimited(Box<BwLimitedRouting>),
}

impl Routing {
    /// Returns the current public server address.
    ///
    /// This is the address that can be used to establish a connection with the server.
    pub(super) fn public_server_addr(&self) -> SocketAddr {
        match self {
            Self::Basic(inner) => inner.public_server_addr(),
            Self::SimpleFirewall(inner) => inner.public_server_addr(),
            Self::ManyToMany(inner) => inner.public_server_addr(),
            Self::BwLimited(inner) => inner.public_server_addr(),
        }
    }

    /// Routes a datagram from client to server.
    fn route_client_to_server(&mut self, now: Instant, transmit: &Transmit) -> RoutingDecision {
        match self {
            Self::Basic(inner) => inner.route_client_to_server(transmit, now),
            Self::SimpleFirewall(inner) => inner.route_client_to_server(transmit, now),
            Self::ManyToMany(inner) => inner.route_client_to_server(transmit, now),
            Self::BwLimited(inner) => inner.route_client_to_server(transmit, now),
        }
    }
    /// Routes a datagram from server to client.
    fn route_server_to_client(&mut self, now: Instant, transmit: &Transmit) -> RoutingDecision {
        match self {
            Self::Basic(inner) => inner.route_server_to_client(transmit, now),
            Self::SimpleFirewall(inner) => inner.route_server_to_client(transmit, now),
            Self::ManyToMany(inner) => inner.route_server_to_client(transmit, now),
            Self::BwLimited(inner) => inner.route_server_to_client(transmit, now),
        }
    }

    pub(super) fn as_basic(&self) -> &BasicRouting {
        match self {
            Self::Basic(inner) => inner,
            _ => panic!("cast to BasicRouting failed, a different routing table is set"),
        }
    }

    pub(super) fn as_basic_mut(&mut self) -> &mut BasicRouting {
        match self {
            Self::Basic(inner) => inner,
            _ => panic!("cast to BasicRouting failed, a different routing table is set"),
        }
    }

    pub(super) fn as_bw_limited(&self) -> &BwLimitedRouting {
        match self {
            Self::BwLimited(inner) => inner,
            _ => panic!("cast to BwLimitedRouting failed, a different routing table is set"),
        }
    }

    /// Sets the one-way latency between the two endpoints.
    pub(super) fn set_latency(&mut self, latency: Duration) {
        match self {
            Self::Basic(basic_routing) => basic_routing.set_latency(latency),
            Self::SimpleFirewall(simple_firewall_routing) => {
                simple_firewall_routing.set_latency(latency)
            }
            Self::ManyToMany(many_to_many_routing) => many_to_many_routing.set_latency(latency),
            Self::BwLimited(bw_limited_routing) => bw_limited_routing.set_latency(latency),
        }
    }
}

#[derive(Debug)]
pub(super) enum RoutingDecision {
    Deliver {
        /// The source address of the delivered packet.
        ///
        /// In other words this becomes the [`FourTuple::remote`] for the receiver.
        src: SocketAddr,
        /// The destination IP address of the delivered packet.
        ///
        /// In other words this becomes the [`FourTuple::local_ip`] for the receiver.
        dst: Option<IpAddr>,
        /// The instant at which the packet should be received on the other end.
        recv_time: Instant,
        /// Whether we want to mark that we have experienced congestion.
        congestion_experienced: bool,
    },
    Drop,
}

/// Routing that is essentially a direct link between the client and server.
///
/// Packets set to the wrong destination are still dropped however. But the source IP they
/// are sent from is ignored, so it is only a primitive kind of routing.
///
/// You may change the addresses of either to make it look like they migrated to a new
/// address.
#[derive(Debug)]
pub(super) struct BasicRouting {
    pub(super) client_addr: SocketAddr,
    pub(super) server_addr: SocketAddr,
    /// The one-way latency from client to server *and* server to client.
    pub(super) latency: Duration,
}

impl From<BasicRouting> for Routing {
    fn from(value: BasicRouting) -> Self {
        Self::Basic(value)
    }
}

impl BasicRouting {
    pub(super) fn set_latency(&mut self, latency: Duration) {
        self.latency = latency;
    }

    fn public_server_addr(&self) -> SocketAddr {
        self.server_addr
    }

    fn route_client_to_server(&mut self, transmit: &Transmit, time: Instant) -> RoutingDecision {
        if transmit.destination == self.server_addr {
            RoutingDecision::Deliver {
                src: self.client_addr,
                dst: Some(transmit.destination.ip()),
                recv_time: time + self.latency,
                congestion_experienced: false,
            }
        } else {
            RoutingDecision::Drop
        }
    }

    fn route_server_to_client(&mut self, transmit: &Transmit, time: Instant) -> RoutingDecision {
        if transmit.destination == self.client_addr {
            RoutingDecision::Deliver {
                src: self.server_addr,
                dst: Some(transmit.destination.ip()),
                recv_time: time + self.latency,
                congestion_experienced: false,
            }
        } else {
            RoutingDecision::Drop
        }
    }

    /// Simulate a passive migration, remaining in the same subnet.
    ///
    /// This increments the last octet of the IP and the port
    pub(super) fn passive_migration(&mut self, side: Side) -> SocketAddr {
        let address = match side {
            Side::Client => &mut self.client_addr,
            Side::Server => &mut self.server_addr,
        };
        let prev_addr = *address;
        match address {
            SocketAddr::V4(socket_addr_v4) => {
                let [a, b, c, d] = socket_addr_v4.ip().octets();
                let mut d = d.wrapping_add(1);
                if d == 0 {
                    // skip the (potential) broadcast address
                    d += 1;
                }
                socket_addr_v4.set_ip(Ipv4Addr::new(a, b, c, d));
            }
            SocketAddr::V6(socket_addr_v6) => {
                let [a, b, c, d, e, f, g, h] = socket_addr_v6.ip().segments();
                socket_addr_v6.set_ip(Ipv6Addr::new(a, b, c, d, e, f, g, h.wrapping_add(1)));
            }
        }
        let new_port = address.port().checked_add(1).unwrap();
        address.set_port(new_port);
        info!(?side, ?prev_addr, new_addr = ?address, "passive migration");
        *address
    }
}

/// Set of uni-directional links between interfaces of a client and server.
///
/// Each entry on the client or server side represents a single interface in a /32
/// subnet. There is at most one peer address which can send to this interface, indicated by
/// the index into the peer's interfaces. If the peer interface does not exist datagrams
/// will be dropped. If the peer sent the packet using a different source address than the
/// allowed interface the datagram will be dropped.
///
/// This implies an interface can only have one incoming link. It does allow creating
/// interface pairs that do not have bi-directional connectivity. E.g.:
///
/// ```rust
/// ManyToManyRouting {
///     client_routes: [("[::1:1]:1", 1), ("[::1:2]:1", 1)],
///     server_routes: [("[::2:1]:1", 1), ("[::2:2]:1", 1)],
/// }
/// ```
///
/// This would allow the client to open up a path from `::1:2` to `::2:2`, but because a
/// path is on the 4-tuple the server would respond from `::2:2` which is not allowed to
/// send to `::1:2` and the response path would drop all datagrams.
#[derive(Debug, Clone)]
pub(super) struct ManyToManyRouting {
    client_routes: Vec<(SocketAddr, usize)>,
    server_routes: Vec<(SocketAddr, usize)>,
    /// The one-way latency from client to server *and* server to client.
    latency: Duration,
}

impl From<ManyToManyRouting> for Routing {
    fn from(value: ManyToManyRouting) -> Self {
        Self::ManyToMany(value)
    }
}

impl ManyToManyRouting {
    fn public_server_addr(&self) -> SocketAddr {
        // Return the address that the first client address can send to.
        self.server_routes[0].0
    }

    fn route_client_to_server(&mut self, transmit: &Transmit, now: Instant) -> RoutingDecision {
        if let Some(client_interface_ip) = transmit.src_ip {
            // If we have a client interface IP, then we use that to build the packet coming in on
            // the other side. But we need to check if that is even connected to the
            // server.
            let Some(&(client_addr, _)) = self
                .server_routes
                .iter()
                .filter(|(addr, _)| *addr == transmit.destination)
                .filter_map(|&(_, idx)| self.client_routes.get(idx))
                .find(|&(addr, _)| addr.ip() == client_interface_ip)
            else {
                // There's no route for given four-tuple.
                return RoutingDecision::Drop;
            };
            RoutingDecision::Deliver {
                src: client_addr,
                dst: Some(transmit.destination.ip()),
                recv_time: now + self.latency,
                congestion_experienced: false,
            }
        } else {
            let Some((_, client_addr_idx)) = self
                .server_routes
                .iter()
                .find(|(addr, _)| *addr == transmit.destination)
            else {
                return RoutingDecision::Drop;
            };
            let Some((client_addr, _)) = self.client_routes.get(*client_addr_idx) else {
                return RoutingDecision::Drop;
            };
            RoutingDecision::Deliver {
                src: *client_addr,
                dst: Some(transmit.destination.ip()),
                recv_time: now + self.latency,
                congestion_experienced: false,
            }
        }
    }

    fn route_server_to_client(&mut self, transmit: &Transmit, now: Instant) -> RoutingDecision {
        if let Some(server_interface_ip) = transmit.src_ip {
            // If we have a server interface IP, then we use that to build the packet coming in on
            // the other side. But we need to check if that is even connected to the
            // client.
            let Some(&(server_addr, _)) = self
                .client_routes
                .iter()
                .filter(|(addr, _)| *addr == transmit.destination)
                .filter_map(|&(_, idx)| self.server_routes.get(idx))
                .find(|&(addr, _)| addr.ip() == server_interface_ip)
            else {
                // There's no route for given four-tuple.
                return RoutingDecision::Drop;
            };
            RoutingDecision::Deliver {
                src: server_addr,
                dst: Some(transmit.destination.ip()),
                recv_time: now + self.latency,
                congestion_experienced: false,
            }
        } else {
            let Some((_, server_addr_idx)) = self
                .client_routes
                .iter()
                .find(|(addr, _)| *addr == transmit.destination)
            else {
                return RoutingDecision::Drop;
            };
            let Some((server_addr, _)) = self.server_routes.get(*server_addr_idx) else {
                return RoutingDecision::Drop;
            };
            RoutingDecision::Deliver {
                src: *server_addr,
                dst: Some(transmit.destination.ip()),
                recv_time: now + self.latency,
                congestion_experienced: false,
            }
        }
    }

    /// Creates new routes from interface addresses and their allowed inbound links.
    ///
    /// Verifies all interface address are unique, and that all inbound links are valid.
    pub(super) fn from_routes(
        client_routes: impl IntoIterator<Item = (impl ToSocketAddrs, usize)>,
        server_routes: impl IntoIterator<Item = (impl ToSocketAddrs, usize)>,
    ) -> Self {
        let client_routes: Vec<_> = client_routes
            .into_iter()
            .map(|(to_sockaddr, idx)| {
                (
                    to_sockaddr
                        .to_socket_addrs()
                        .expect("bad SocketAddr")
                        .next()
                        .expect("missing SocketAddr"),
                    idx,
                )
            })
            .collect();
        let server_routes: Vec<_> = server_routes
            .into_iter()
            .map(|(to_sockaddr, idx)| {
                (
                    to_sockaddr
                        .to_socket_addrs()
                        .expect("bad SocketAddr")
                        .next()
                        .expect("missing SocketAddr"),
                    idx,
                )
            })
            .collect();
        for (_, idx) in client_routes.iter() {
            assert!(*idx < server_routes.len(), "routing table corrupt");
        }
        for (_, idx) in server_routes.iter() {
            assert!(*idx < client_routes.len(), "routing table corrupt");
        }
        let mut all_addrs = client_routes.clone();
        all_addrs.extend_from_slice(&server_routes);
        all_addrs.dedup_by_key(|(addr, _idx)| *addr);
        assert_eq!(
            all_addrs.len(),
            client_routes.len() + server_routes.len(),
            "Duplicate interface addresses used"
        );
        Self {
            client_routes,
            server_routes,
            latency: Duration::from_millis(1),
        }
    }

    /// Each interface has an outgoing link to the peer's interface with the same index.
    ///
    /// This produces a routing table where each link is bi-directional (or symmetric) and
    /// connected to the corresponding index of the peer interfaces.
    ///
    /// Client and server have the same number of interfaces.
    pub(super) fn simple_symmetric(
        client_addrs: impl IntoIterator<Item = SocketAddr>,
        server_addrs: impl IntoIterator<Item = SocketAddr>,
    ) -> Self {
        let mut client_routes = Vec::new();
        let mut server_routes = Vec::new();

        for (idx, (client_addr, server_addr)) in
            client_addrs.into_iter().zip(server_addrs).enumerate()
        {
            client_routes.push((client_addr, idx));
            server_routes.push((server_addr, idx));
        }

        Self {
            client_routes,
            server_routes,
            latency: Duration::from_millis(1),
        }
    }

    /// Adds a new route from an existing server address to a new client address.
    pub(super) fn add_client_route(&mut self, client_addr: SocketAddr, server_addr_idx: usize) {
        assert!(server_addr_idx < self.server_routes.len());
        self.client_routes.push((client_addr, server_addr_idx));
    }

    /// Adds a new route from an existing client address to a new server address.
    pub(super) fn add_server_route(&mut self, server_addr: SocketAddr, client_addr_idx: usize) {
        assert!(client_addr_idx < self.client_routes.len());
        self.server_routes.push((server_addr, client_addr_idx));
    }

    pub(super) fn client_addr(&self, idx: usize) -> Option<SocketAddr> {
        let (addr, _) = self.client_routes.get(idx)?;
        Some(*addr)
    }

    pub(super) fn server_addr(&self, idx: usize) -> Option<SocketAddr> {
        let (addr, _) = self.server_routes.get(idx)?;
        Some(*addr)
    }

    pub(super) fn sim_client_migration(
        &mut self,
        route_idx: usize,
        modify_fn: impl Fn(SocketAddr) -> SocketAddr,
    ) -> Option<SocketAddr> {
        let route = self.client_routes.get_mut(route_idx)?;
        route.0 = modify_fn(route.0);
        Some(route.0)
    }

    pub(super) fn sim_server_migration(
        &mut self,
        route_idx: usize,
        modify_fn: impl Fn(SocketAddr) -> SocketAddr,
    ) -> Option<SocketAddr> {
        let route = self.server_routes.get_mut(route_idx)?;
        route.0 = modify_fn(route.0);
        Some(route.0)
    }

    pub(super) fn set_latency(&mut self, latency: Duration) {
        self.latency = latency;
    }
}

/// A routing table with one open and one firewalled interface.
///
/// This essentially behaves like a Destination Endpoint Independent Mapping NAT with
/// address and port filtering: EIM + ADF in [RFC4748] terminology. But without having to
/// simulate the public side of the network.
///
/// This same routing can be used for EIM + EIF: Endpoint-Independent filtering. In this
/// case the filtering is effectively opened by the QAD probe, so all that is needed is
/// configure it with [`Self::client_firewall_open`] and/or [`Self::server_firewall_open`]
/// from the start.
///
/// This is pretty simplistic, but tests the basics.
///
/// The client and server both have 2 interfaces:
///
/// 1. One "direct" interface, which has a link to the peer's "direct" interface.
/// 2. One "nat" interface, which has a link to the peer's "nat" interface. This link however does
///    not allow an incoming packet unless it has seen an outgoing packet first.
///
/// When an outgoing transmit has no `src_ip` is set, the source IP is set based on the
/// destination. This is the same as the kernel selecting the correct outbound interface. If
/// an outgoing transmit has an `src_ip` of an interface that is not linked to the interface
/// of the destination IP then a transmit is dropped.
///
/// [RFC4748]: https://www.rfc-editor.org/info/rfc4787/#section-4.1
#[derive(Debug)]
pub(super) struct SimpleFirewallRouting {
    /// Whether the client has sent a packet from `client_nat` to `server_nat`.
    ///
    /// If so packets from `server_nat` to `client_nat` will be allowed. If not they will be
    /// dropped.
    pub(super) client_firewall_open: bool,
    /// Whether the server has sent a packet from `server_nat` to `client_nat`.
    pub(super) server_firewall_open: bool,
    /// The one-way latency from client to server *and* server to client.
    pub(super) latency: Duration,
}

impl From<SimpleFirewallRouting> for Routing {
    fn from(value: SimpleFirewallRouting) -> Self {
        Self::SimpleFirewall(value)
    }
}

impl SimpleFirewallRouting {
    /// The address of the client's non-firewalled interface.
    ///
    /// IPv6 address `::1:1`. This is a normal unicast address.
    /// - `::1:1` is for the first client address.
    /// - `::1:0/112` is the subnet used for all client addresses.
    pub(super) const CLIENT_DIRECT_ADDR: SocketAddr = Pair::CLIENT_ADDR;
    /// The address of the server's non-firewalled interface.
    ///
    /// IPv6 address `::2:1`. This is a normal unicast address.
    /// - `::2:1` is for the first server address.
    /// - `::2:0/112` is the subnet used for all server addresses.
    pub(super) const SERVER_DIRECT_ADDR: SocketAddr = Pair::SERVER_ADDR;
    /// The address of the client's firewalled interface.
    ///
    /// IPv6 address `::1:2`. This is a normal IPv6 unicast address.
    /// - `::1:2` is for the second client address.
    /// - `::1:0/112` is the subnet used for all client addresses.
    pub(super) const CLIENT_FW_ADDR: SocketAddr =
        SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 1, 2)), 1);
    /// The address of the server's firewalled interface.
    ///
    /// IPv6 address `::2:2`. This is a normal IPv6 unicast address.
    /// - `::2:1` is for the second server address.
    /// - `::2:0/112` is the subnet used for all server addresses.
    pub(super) const SERVER_FW_ADDR: SocketAddr =
        SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 2, 2)), 1);

    pub(super) fn new() -> Self {
        Self {
            client_firewall_open: false,
            server_firewall_open: false,
            latency: Duration::ZERO,
        }
    }

    pub(super) fn set_latency(&mut self, latency: Duration) {
        self.latency = latency;
    }

    fn public_server_addr(&self) -> SocketAddr {
        Self::SERVER_DIRECT_ADDR
    }

    /// Routes a datagram from client to server.
    ///
    /// Returns the address the server will observe as the sender of the datagram. Or `None`
    /// if there is no open link.
    ///
    /// If there is no [`Transmit::src_ip`] then this routing table selects one based on the
    /// destination, if reachable. Otherwise if the `src_ip` does not match an open link the
    /// datagram is blocked.
    fn route_client_to_server(&mut self, transmit: &Transmit, now: Instant) -> RoutingDecision {
        // Find the address this datagram SHOULD have been sent on to be able to reach the
        // destination.
        let link_src = if transmit.destination == Self::SERVER_DIRECT_ADDR {
            Self::CLIENT_DIRECT_ADDR
        } else if transmit.destination == Self::SERVER_FW_ADDR {
            Self::CLIENT_FW_ADDR
        } else {
            debug!(
                ?transmit.src_ip,
                ?transmit.destination,
                "transmit dropped: unknown destination (network unreachable)",
            );
            return RoutingDecision::Drop;
        };

        // If the datagram is NOT sent from this source then it can't be sent.
        if transmit.src_ip.unwrap_or_else(|| link_src.ip()) != link_src.ip() {
            debug!(
                ?transmit.src_ip,
                ?transmit.destination,
                "transmit dropped: sent from wrong source (network unreachable)",
            );
            return RoutingDecision::Drop;
        }

        // Open the local firewall for outgoing packet.
        if link_src == Self::CLIENT_FW_ADDR && !self.client_firewall_open {
            info!("client firewall opened");
            self.client_firewall_open = true;
        }

        if transmit.destination == Self::SERVER_FW_ADDR && !self.server_firewall_open {
            debug!(
                ?transmit.src_ip,
                ?transmit.destination,
                "transmit dropped: blocked by server firewall",
            );
            return RoutingDecision::Drop;
        }

        // Allow the datagram to be delivered.
        RoutingDecision::Deliver {
            src: link_src,
            dst: Some(transmit.destination.ip()),
            recv_time: now + self.latency,
            congestion_experienced: false,
        }
    }

    /// Routes a datagram from server to client.
    ///
    /// Returns the address the client will observe as the sender of the datagram. Or `None`
    /// if there is no open link.
    ///
    /// If there is no [`Transmit::src_ip`] then this routing table selects one based on the
    /// destination, if reachable. Otherwise if the `src_ip` does not match an open link the
    /// datagram is blocked.
    fn route_server_to_client(&mut self, transmit: &Transmit, now: Instant) -> RoutingDecision {
        // Find the address this datagram SHOULD have been sent on to be able to reach the
        // destination.
        let link_src = if transmit.destination == Self::CLIENT_DIRECT_ADDR {
            Self::SERVER_DIRECT_ADDR
        } else if transmit.destination == Self::CLIENT_FW_ADDR {
            Self::SERVER_FW_ADDR
        } else {
            debug!(
                ?transmit.src_ip,
                ?transmit.destination,
                "transmit dropped: unknown destination (network unreachable)",
            );
            return RoutingDecision::Drop;
        };

        // If the datagram is NOT sent from this source then it can't be sent.
        if transmit.src_ip.unwrap_or_else(|| link_src.ip()) != link_src.ip() {
            debug!(
                ?transmit.src_ip,
                ?transmit.destination,
                "transmit dropped: sent from wrong source (network unreachable)",
            );
            return RoutingDecision::Drop;
        }

        // Open the local firewall for outgoing packet.
        if link_src == Self::SERVER_FW_ADDR && !self.server_firewall_open {
            info!("server firewall opened");
            self.server_firewall_open = true;
        }

        if transmit.destination == Self::CLIENT_FW_ADDR && !self.client_firewall_open {
            debug!(
                ?transmit.src_ip,
                ?transmit.destination,
                "transmit dropped: blocked by client firewall",
            );
            return RoutingDecision::Drop;
        }

        // Allow the datagram to be delivered.
        RoutingDecision::Deliver {
            src: link_src,
            dst: Some(transmit.destination.ip()),
            recv_time: now + self.latency,
            congestion_experienced: false,
        }
    }
}

#[derive(Debug)]
pub(super) struct BwLimitedRouting {
    client_addr: SocketAddr,
    server_addr: SocketAddr,

    limiter_client_to_server: Limiter,
    limiter_server_to_client: Limiter,

    latency: Duration,
}

/// Tunable parameters for [`BwLimitedRouting`].
#[derive(Debug)]
pub(super) struct BwLimitConfig {
    /// The maximum throughput of the simulated link, in each direction.
    pub(super) bytes_per_second: u64,
    /// The send buffer size in bytes.
    ///
    /// Once the queue exceeds this, packets are tail-dropped.
    pub(super) buffer_size: u32,
    /// Whether packets are marked CE once the queue is half full, as a classic AQM does.
    pub(super) marks_ce: bool,
    /// The one-way latency of the simulated link, applied to both directions.
    pub(super) latency: Duration,
}

impl From<BwLimitedRouting> for Routing {
    fn from(value: BwLimitedRouting) -> Self {
        Self::BwLimited(Box::new(value))
    }
}

impl BwLimitedRouting {
    pub(super) fn new(
        client_addr: SocketAddr,
        server_addr: SocketAddr,
        now: Instant,
        config: BwLimitConfig,
    ) -> Self {
        let BwLimitConfig {
            bytes_per_second,
            buffer_size,
            marks_ce,
            latency,
        } = config;
        Self {
            client_addr,
            server_addr,
            limiter_client_to_server: Limiter::new(bytes_per_second, buffer_size, marks_ce, now),
            limiter_server_to_client: Limiter::new(bytes_per_second, buffer_size, marks_ce, now),
            latency,
        }
    }

    /// What the client-to-server queue has seen.
    pub(super) fn client_to_server(&self) -> &QueueStats {
        &self.limiter_client_to_server.stats
    }

    pub(super) fn set_latency(&mut self, latency: Duration) {
        self.latency = latency;
    }

    fn public_server_addr(&self) -> SocketAddr {
        self.server_addr
    }

    fn route_client_to_server(&mut self, transmit: &Transmit, now: Instant) -> RoutingDecision {
        if transmit.destination == self.server_addr {
            if let Some((sent_time, congestion_experienced)) = self
                .limiter_client_to_server
                .time_of_send(now, transmit.size)
            {
                RoutingDecision::Deliver {
                    src: self.client_addr,
                    dst: Some(transmit.destination.ip()),
                    recv_time: sent_time + self.latency,
                    congestion_experienced,
                }
            } else {
                info!("dropping queue tail");
                RoutingDecision::Drop
            }
        } else {
            RoutingDecision::Drop
        }
    }

    fn route_server_to_client(&mut self, transmit: &Transmit, now: Instant) -> RoutingDecision {
        if transmit.destination == self.client_addr {
            if let Some((sent_time, congestion_experienced)) = self
                .limiter_server_to_client
                .time_of_send(now, transmit.size)
            {
                RoutingDecision::Deliver {
                    src: self.server_addr,
                    dst: Some(transmit.destination.ip()),
                    recv_time: sent_time + self.latency,
                    congestion_experienced,
                }
            } else {
                info!("dropping queue tail");
                RoutingDecision::Drop
            }
        } else {
            RoutingDecision::Drop
        }
    }
}

/// What a [`BwLimitedRouting`] queue has seen.
#[derive(Debug, Default, Clone)]
pub(super) struct QueueStats {
    /// Packets tail-dropped
    pub(super) dropped: u64,
    /// Packets marked CE
    pub(super) marked: u64,
    /// Packets queued for delivery
    pub(super) queued: u32,
    /// The queueing delay delivered packets met, summed
    pub(super) total_delay: Duration,
    /// The longest queueing delay a delivered packet met
    pub(super) max_delay: Duration,
    /// How long the link spent serving packets that queued past half full, the marking
    /// threshold, so how long the sender took to answer congestion, summed over the run
    pub(super) congested: Duration,
}

impl QueueStats {
    /// The mean queueing delay delivered packets met.
    pub(super) fn mean_delay(&self) -> Duration {
        self.total_delay / self.queued.max(1)
    }
}

#[derive(Debug)]
struct Limiter {
    time_per_byte: Duration,
    finished_sending_at: Instant,
    max_queue: Duration,
    marks_ce: bool,
    stats: QueueStats,
}

impl Limiter {
    fn new(bytes_per_second: u64, buffer_size: u32, marks_ce: bool, now: Instant) -> Self {
        const ONE_SEC_IN_NANOS: u64 = 1_000_000_000;
        let time_per_byte = Duration::from_nanos(ONE_SEC_IN_NANOS / bytes_per_second);
        let max_queue = buffer_size * time_per_byte;
        Self {
            time_per_byte,
            max_queue,
            finished_sending_at: now,
            marks_ce,
            stats: QueueStats::default(),
        }
    }

    fn time_of_send(&mut self, now: Instant, num_bytes: usize) -> Option<(Instant, bool)> {
        let delay = self.finished_sending_at.saturating_duration_since(now);
        if delay > self.max_queue {
            self.stats.dropped += 1;
            return None;
        }
        let service = num_bytes as u32 * self.time_per_byte;
        self.stats.queued += 1;
        self.stats.total_delay += delay;
        self.stats.max_delay = self.stats.max_delay.max(delay);
        if delay > self.max_queue / 2 {
            self.stats.congested += service;
        }

        self.finished_sending_at = cmp::max(now, self.finished_sending_at) + service;

        // We mark the CE bit once the queue is 50% full
        let experienced_congestion =
            self.marks_ce && self.finished_sending_at > now + self.max_queue / 2;
        self.stats.marked += experienced_congestion as u64;

        Some((self.finished_sending_at, experienced_congestion))
    }
}
