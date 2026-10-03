//! End-to-end tests for Internal Service hosting on the virtual data plane.
//!
//! These drive two real portable instances connected by a Ring tunnel: one
//! binds a service on its own virtual address, the other reaches it through
//! the overlay. A host OS socket is never created for overlay traffic.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{
    InternalService, InternalServiceContext, InternalServiceHost, InternalServiceRegistry,
};
use crate::config::peers::PeerRuntimeSnapshot;
use crate::config::runtime::CoreRuntimeConfigStore;
use crate::config::{IpPrefix, NetworkIdentity};
use crate::gateway::dataplane::DataPlaneRuntime;
use crate::host::packet::{HostPacketReceiver, host_packet_channel};
use crate::host::testkit::TestHost;
use crate::peers::peer_manager::{PeerManagerCore, PortablePeerManagerConfig};
use crate::socket::SocketContext;
use crate::tunnel::ring::RingTunnelRegistry;

struct Endpoint {
    gateway: Arc<DataPlaneRuntime<TestHost>>,
    peer_manager: Arc<PeerManagerCore>,
    _packet_receiver: HostPacketReceiver,
    ip: cidr::Ipv4Inet,
}

fn endpoint(host: Arc<TestHost>, ip: cidr::Ipv4Inet, network: &str) -> Endpoint {
    let mut runtime = PeerRuntimeSnapshot::default().runtime;
    runtime.core.node.peer_id = None;
    runtime.core.node.network_name = network.to_owned();
    runtime.core.routes.ipv4 = Some(
        IpPrefix::new(IpAddr::V4(ip.address()), ip.network_length()).expect("valid IPv4 prefix"),
    );
    runtime.network_identity = NetworkIdentity {
        network_name: network.to_owned(),
        network_secret: Some("shared-secret".to_owned()),
        network_secret_digest: None,
    };
    // These tests exercise the data plane, not the cipher, and the portable
    // core build has no AEAD backend to satisfy the default algorithm.
    runtime.core.peer_policy.encryption_required = false;
    let peer_config = PortablePeerManagerConfig::new(runtime);
    let runtime_config = CoreRuntimeConfigStore::new(
        crate::config::runtime::CoreRuntimeConfig::default(),
        Arc::new(peer_config.snapshot.clone()),
    );
    let (packet_sender, packet_receiver) = host_packet_channel();
    let peer_manager = Arc::new(
        PeerManagerCore::new_portable_for_test(peer_config, packet_sender)
            .expect("build portable peer manager"),
    );
    let gateway = DataPlaneRuntime::new(
        runtime_config,
        peer_manager.clone(),
        None,
        host,
        SocketContext::default(),
    );
    Endpoint {
        gateway,
        peer_manager,
        _packet_receiver: packet_receiver,
        ip,
    }
}

/// Echoes one length-prefixed message back; enough to prove a service session
/// crosses the overlay intact.
struct EchoService {
    served: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl InternalService<TestHost> for EchoService {
    fn name(&self) -> &str {
        "echo"
    }

    async fn serve(
        &self,
        mut stream: crate::gateway::DataPlaneTcpStream,
        _peer_addr: SocketAddr,
        _context: InternalServiceContext<TestHost>,
    ) -> anyhow::Result<()> {
        self.served.store(true, Ordering::Release);
        let mut buf = [0u8; 5];
        stream.read_exact(&mut buf).await?;
        let mut reversed = buf;
        reversed.reverse();
        stream.write_all(&reversed).await?;
        stream.flush().await?;
        Ok(())
    }
}

async fn pair() -> (Endpoint, Endpoint) {
    let host = Arc::new(TestHost::default());
    let a = endpoint(
        host.clone(),
        "10.126.126.1/24".parse().unwrap(),
        "internal-service",
    );
    let b = loop {
        let b = endpoint(
            host.clone(),
            "10.126.126.2/24".parse().unwrap(),
            "internal-service",
        );
        if b.peer_manager.my_peer_id() != a.peer_manager.my_peer_id() {
            break b;
        }
    };

    let (run_a, run_b) = tokio::join!(a.peer_manager.run(), b.peer_manager.run());
    run_a.expect("peer manager a");
    run_b.expect("peer manager b");
    let (start_a, start_b) = tokio::join!(a.gateway.start_runtime(), b.gateway.start_runtime());
    start_a.expect("gateway a");
    start_b.expect("gateway b");

    let registry = Arc::new(RingTunnelRegistry::default());
    let listener_id = uuid::Uuid::new_v4();
    let mut listener = registry.bind(listener_id).unwrap();
    let client_tunnel = registry.connect(listener_id).unwrap().into_tunnel();
    let server_tunnel = listener.accept().await.unwrap().into_tunnel();
    let (client, server) = tokio::join!(
        b.peer_manager.add_client_tunnel(client_tunnel, true),
        a.peer_manager.add_tunnel_as_server(server_tunnel, true),
    );
    client.expect("client tunnel");
    server.expect("server tunnel");

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if a.peer_manager
                .list_route_snapshots()
                .await
                .iter()
                .any(|route| {
                    route.peer_id == b.peer_manager.my_peer_id()
                        && route.ipv4_addr == Some(b.ip.into())
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Ring peers did not exchange routes");

    (a, b)
}

async fn shutdown(a: &Endpoint, b: &Endpoint) {
    tokio::join!(a.gateway.stop_runtime(), b.gateway.stop_runtime());
    tokio::join!(
        a.peer_manager.clear_resources(),
        b.peer_manager.clear_resources()
    );
}

#[tokio::test]
async fn internal_service_is_reachable_through_the_virtual_address() {
    let (a, b) = pair().await;

    let served = Arc::new(AtomicBool::new(false));
    let registry = Arc::new(InternalServiceRegistry::<TestHost>::new());
    registry
        .register(
            10022,
            Arc::new(EchoService {
                served: served.clone(),
            }),
        )
        .expect("register echo service");
    let host = InternalServiceHost::new(a.gateway.clone(), registry, Duration::from_secs(10));
    host.start().await.expect("start internal service host");

    let listeners = host.listeners();
    assert_eq!(listeners.len(), 1);
    assert_eq!(
        listeners[0].local_addr.unwrap().ip(),
        IpAddr::V4(Ipv4Addr::new(10, 126, 126, 1))
    );

    // The overlay client dials the *virtual* address of the serving node.
    let mut stream = b
        .gateway
        .data_plane_tcp_connect(
            "10.126.126.1:10022".parse().unwrap(),
            Duration::from_secs(10),
        )
        .await
        .expect("connect to virtual service");
    stream.write_all(b"hello").await.expect("write");
    stream.flush().await.expect("flush");
    let mut echo = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut echo))
        .await
        .expect("read timed out")
        .expect("read");
    assert_eq!(&echo, b"olleh");
    assert!(served.load(Ordering::Acquire));

    host.stop().await;
    assert!(!host.is_started());
    shutdown(&a, &b).await;
}

#[tokio::test]
async fn independent_ports_serve_independent_services() {
    let (a, b) = pair().await;

    let registry = Arc::new(InternalServiceRegistry::<TestHost>::new());
    registry
        .register(
            10022,
            Arc::new(EchoService {
                served: Arc::new(AtomicBool::new(false)),
            }),
        )
        .unwrap();
    registry
        .register(
            10023,
            Arc::new(EchoService {
                served: Arc::new(AtomicBool::new(false)),
            }),
        )
        .unwrap();
    let host = InternalServiceHost::new(a.gateway.clone(), registry, Duration::from_secs(10));
    host.start().await.unwrap();

    let mut bound = host
        .listeners()
        .into_iter()
        .map(|listener| listener.local_addr.unwrap())
        .collect::<Vec<_>>();
    bound.sort();
    assert_eq!(
        bound,
        vec![
            "10.126.126.1:10022".parse::<SocketAddr>().unwrap(),
            "10.126.126.1:10023".parse::<SocketAddr>().unwrap(),
        ]
    );

    for port in [10022u16, 10023u16] {
        let mut stream = b
            .gateway
            .data_plane_tcp_connect(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 126, 126, 1)), port),
                Duration::from_secs(10),
            )
            .await
            .expect("connect");
        stream.write_all(b"abcde").await.unwrap();
        stream.flush().await.unwrap();
        let mut echo = [0u8; 5];
        stream.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"edcba");
    }

    host.stop().await;
    shutdown(&a, &b).await;
}

#[tokio::test]
async fn stopped_host_releases_the_virtual_port() {
    let (a, b) = pair().await;

    let registry = Arc::new(InternalServiceRegistry::<TestHost>::new());
    registry
        .register(
            10022,
            Arc::new(EchoService {
                served: Arc::new(AtomicBool::new(false)),
            }),
        )
        .unwrap();
    let host = InternalServiceHost::new(a.gateway.clone(), registry, Duration::from_secs(10));
    host.start().await.unwrap();
    host.stop().await;

    // Port released means a second host can bind the same port again.
    let registry = Arc::new(InternalServiceRegistry::<TestHost>::new());
    registry
        .register(
            10022,
            Arc::new(EchoService {
                served: Arc::new(AtomicBool::new(false)),
            }),
        )
        .unwrap();
    let second = InternalServiceHost::new(a.gateway.clone(), registry, Duration::from_secs(10));
    second.start().await.unwrap();
    assert!(second.listeners()[0].local_addr.is_some());

    second.stop().await;
    shutdown(&a, &b).await;
}
