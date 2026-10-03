//! Portable Internal Service hosting on the EasyTier data plane.
//!
//! An Internal Service is reached through the node's own virtual address, not
//! through a host socket: a peer connects to `<virtual ip>:<port>`, the
//! data-plane smoltcp stack terminates that TCP connection, and the accepted
//! stream is handed to the registered service. Nothing here is SSH-specific;
//! SSH is one implementation behind [`InternalService`].
//!
//! Ownership: the data plane owns the virtual TCP stack and its flows
//! ([`crate::gateway::dataplane`]); this module owns only the pairing between a
//! bound virtual port and the service that serves it.

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::gateway::dataplane::{
    DataPlaneError, DataPlaneRuntime, DataPlaneTcpListener, DataPlaneTcpStream,
};
use crate::socket::tcp::{VirtualTcpListenerFactory, VirtualTcpSocketFactory};
use crate::socket::udp::VirtualUdpSocketFactory;

/// Runtime capabilities a service needs while serving a session.
///
/// Cloning is cheap; the handle stays valid after the host stops, so a service
/// must treat a failed dial as a normal session error.
pub struct InternalServiceContext<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    data_plane: Arc<DataPlaneRuntime<H>>,
    connect_timeout: Duration,
}

impl<H> Clone for InternalServiceContext<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    fn clone(&self) -> Self {
        Self {
            data_plane: self.data_plane.clone(),
            connect_timeout: self.connect_timeout,
        }
    }
}

impl<H> InternalServiceContext<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    /// Opens a virtual TCP connection to another overlay address.
    ///
    /// Used by services that must reach a third virtual node without creating a
    /// host socket (SSH local/dynamic forwarding, for example).
    pub async fn connect(
        &self,
        dst_addr: SocketAddr,
    ) -> Result<DataPlaneTcpStream, DataPlaneError> {
        self.data_plane
            .data_plane_tcp_connect(dst_addr, self.connect_timeout)
            .await
    }

    /// Binds an extra virtual TCP port on the node's own virtual address.
    ///
    /// A service uses this for runtime listeners it was not configured with,
    /// such as an SSH remote forward (`ssh -R`). The caller owns the returned
    /// listener and releases the port when it drops.
    pub async fn bind(&self, port: u16) -> Result<DataPlaneTcpListener, DataPlaneError> {
        self.data_plane
            .data_plane_tcp_bind(port, self.connect_timeout)
            .await
    }
}

/// A service reachable through the node's virtual TCP address.
///
/// Implementations receive an accepted overlay stream and serve the complete
/// connection on it. They must not create host listen sockets.
#[async_trait::async_trait]
pub trait InternalService<H>: Send + Sync + 'static
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    fn name(&self) -> &str;

    async fn serve(
        &self,
        stream: DataPlaneTcpStream,
        peer_addr: SocketAddr,
        context: InternalServiceContext<H>,
    ) -> anyhow::Result<()>;
}

struct RegisteredService<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    name: String,
    service: Arc<dyn InternalService<H>>,
}

/// Virtual port to service mapping for one instance.
///
/// Registration happens before the instance starts, which is when the listener
/// set is decided; there is no runtime removal, because a started service keeps
/// its own handle to the listener it was bound with.
///
/// Port zero means "let the data plane pick a free virtual port"; the bound
/// address of such an entry is observable through
/// [`InternalServiceHost::listeners`].
pub struct InternalServiceRegistry<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    services: Mutex<BTreeMap<u16, RegisteredService<H>>>,
}

impl<H> Default for InternalServiceRegistry<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    fn default() -> Self {
        Self {
            services: Mutex::new(BTreeMap::new()),
        }
    }
}

impl<H> InternalServiceRegistry<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, port: u16, service: Arc<dyn InternalService<H>>) -> anyhow::Result<()> {
        let mut services = self.services.lock().unwrap();
        if services.contains_key(&port) {
            anyhow::bail!("virtual port {port} already has an internal service");
        }
        services.insert(
            port,
            RegisteredService {
                name: service.name().to_owned(),
                service,
            },
        );
        Ok(())
    }

    /// Requested virtual ports paired with their service name, in port order.
    pub fn entries(&self) -> Vec<(u16, String)> {
        self.services
            .lock()
            .unwrap()
            .iter()
            .map(|(port, registered)| (*port, registered.name.clone()))
            .collect()
    }

    fn service(&self, port: u16) -> Option<Arc<dyn InternalService<H>>> {
        self.services
            .lock()
            .unwrap()
            .get(&port)
            .map(|registered| registered.service.clone())
    }
}

pub struct InternalServiceListenerSnapshot {
    pub requested_port: u16,
    pub local_addr: Option<SocketAddr>,
    pub service: String,
}

/// Binds every registered service to the node's virtual address and serves it.
///
/// One accept task per service; a service that fails to bind is reported and
/// the remaining services stay available. Stopping the host cancels every
/// accept task and releases the virtual ports.
pub struct InternalServiceHost<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    data_plane: Arc<DataPlaneRuntime<H>>,
    registry: Arc<InternalServiceRegistry<H>>,
    connect_timeout: Duration,
    tasks: Mutex<JoinSet<()>>,
    bound: Mutex<Vec<(u16, SocketAddr)>>,
    cancel: CancellationToken,
    started: AtomicBool,
}

impl<H> InternalServiceHost<H>
where
    H: VirtualTcpSocketFactory + VirtualTcpListenerFactory + VirtualUdpSocketFactory,
{
    pub(crate) fn new(
        data_plane: Arc<DataPlaneRuntime<H>>,
        registry: Arc<InternalServiceRegistry<H>>,
        connect_timeout: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            data_plane,
            registry,
            connect_timeout,
            tasks: Mutex::new(JoinSet::new()),
            bound: Mutex::new(Vec::new()),
            cancel: CancellationToken::new(),
            started: AtomicBool::new(false),
        })
    }

    pub fn registry(&self) -> &Arc<InternalServiceRegistry<H>> {
        &self.registry
    }

    pub fn is_started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    /// Service name plus the virtual address each service is actually bound to.
    pub fn listeners(&self) -> Vec<InternalServiceListenerSnapshot> {
        let bound = self.bound.lock().unwrap();
        self.registry
            .entries()
            .into_iter()
            .map(
                |(requested_port, service)| InternalServiceListenerSnapshot {
                    requested_port,
                    local_addr: bound
                        .iter()
                        .find(|(port, _)| *port == requested_port)
                        .map(|(_, addr)| *addr),
                    service,
                },
            )
            .collect()
    }

    pub async fn start(self: &Arc<Self>) -> anyhow::Result<()> {
        if self.started.swap(true, Ordering::AcqRel) {
            return Ok(());
        }

        for (port, name) in self.registry.entries() {
            if let Err(error) = self.bind_service(port).await {
                tracing::error!(port, service = %name, ?error, "internal service bind failed");
            }
        }
        Ok(())
    }

    async fn bind_service(self: &Arc<Self>, port: u16) -> anyhow::Result<()> {
        let service = self
            .registry
            .service(port)
            .ok_or_else(|| anyhow::anyhow!("internal service on port {port} disappeared"))?;
        // The data plane binds on the node's own virtual address, never on a
        // host network interface.
        let mut listener = self
            .data_plane
            .data_plane_tcp_bind(port, self.connect_timeout)
            .await?;
        let local_addr = listener.local_addr();
        self.bound.lock().unwrap().push((port, local_addr));

        let name = service.name().to_owned();
        let cancel = CancellationToken::new();
        let host_cancel = self.cancel.clone();
        let context = InternalServiceContext {
            data_plane: self.data_plane.clone(),
            connect_timeout: self.connect_timeout,
        };
        tracing::info!(
            port,
            service = %name,
            %local_addr,
            "internal service bound on virtual address"
        );
        self.tasks.lock().unwrap().spawn(async move {
            loop {
                let (stream, peer_addr) = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    accepted = listener.accept() => match accepted {
                        Ok(accepted) => accepted,
                        Err(error) if host_cancel.is_cancelled() => {
                            tracing::debug!(port, service = %name, ?error, "internal service listener closed");
                            break;
                        }
                        Err(error) => {
                            tracing::warn!(port, service = %name, ?error, "internal service accept failed");
                            continue;
                        }
                    },
                };
                let service = service.clone();
                let context = context.clone();
                let name = name.clone();
                tokio::spawn(async move {
                    if let Err(error) = service.serve(stream, peer_addr, context).await {
                        tracing::debug!(port, service = %name, %peer_addr, ?error, "internal service session ended");
                    }
                });
            }
            tracing::info!(port, service = %name, "internal service listener stopped");
        });
        Ok(())
    }

    pub async fn stop(&self) {
        if !self.started.swap(false, Ordering::AcqRel) {
            return;
        }
        self.cancel.cancel();
        let mut tasks = {
            let mut tasks = self.tasks.lock().unwrap();
            std::mem::replace(&mut *tasks, JoinSet::new())
        };
        // Accept tasks observe the cancellation token; shutting the JoinSet down
        // also drops every `DataPlaneTcpListener`, releasing its virtual port.
        tasks.shutdown().await;
        self.bound.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod e2e_tests;
#[cfg(test)]
mod tests;
