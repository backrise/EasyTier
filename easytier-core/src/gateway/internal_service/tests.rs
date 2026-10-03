use std::{net::SocketAddr, sync::Arc};

use super::{InternalService, InternalServiceRegistry};

struct TestService;

#[async_trait::async_trait]
impl InternalService<crate::host::testkit::TestHost> for TestService {
    fn name(&self) -> &str {
        "test"
    }

    async fn serve(
        &self,
        _stream: crate::gateway::DataPlaneTcpStream,
        _peer_addr: SocketAddr,
        _context: super::InternalServiceContext<crate::host::testkit::TestHost>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

#[test]
fn registry_rejects_duplicate_ports_and_lists_services() {
    let registry = InternalServiceRegistry::<crate::host::testkit::TestHost>::new();
    registry
        .register(22, Arc::new(TestService))
        .expect("first service registration");
    assert_eq!(registry.entries(), vec![(22, "test".to_owned())]);

    // One virtual port serves one service: a second registration on the same
    // port is a configuration error, not a silent replacement.
    assert!(registry.register(22, Arc::new(TestService)).is_err());
    assert_eq!(registry.entries(), vec![(22, "test".to_owned())]);

    // A different port is independent.
    registry
        .register(23, Arc::new(TestService))
        .expect("second port registration");
    assert_eq!(
        registry.entries(),
        vec![(22, "test".to_owned()), (23, "test".to_owned())]
    );
}
