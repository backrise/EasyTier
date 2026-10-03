// This module is copy and modified from https://github.com/fanyang89/libdns
#[cfg(all(feature = "magic-dns", feature = "tun"))]
pub(crate) mod config;
#[cfg(all(feature = "magic-dns", feature = "tun"))]
pub(crate) mod server;
#[cfg(all(feature = "magic-dns", feature = "tun"))]
pub(crate) mod zone;

#[cfg(all(feature = "magic-dns", feature = "tun"))]
pub mod client_instance;
#[cfg(all(feature = "magic-dns", feature = "tun"))]
mod records;
#[cfg(all(feature = "magic-dns", feature = "tun"))]
pub mod runner;
#[cfg(all(feature = "magic-dns", feature = "tun"))]
pub mod server_instance;
#[cfg(all(feature = "magic-dns", feature = "tun"))]
pub mod system_config;

#[cfg(all(test, feature = "tun", feature = "magic-dns"))]
mod tests;

/// Subdomain that namespaces a node's Internal Services (see
/// `docs/feature-sshd.md`).
#[cfg(feature = "magic-dns")]
const INTERNAL_SERVICE_SUBDOMAIN: &str = "internal";

/// Fixed DNS namespace for a node's Internal Services, derived from the
/// configured base zone so the base zone stays configurable:
/// `et.net.` -> `internal.et.net.`.
#[cfg(feature = "magic-dns")]
pub(crate) fn internal_service_zone(base_zone: &str) -> String {
    format!("{}.{}", INTERNAL_SERVICE_SUBDOMAIN, base_zone)
}

/// Every zone the server must stay authoritative for, base zone first.
#[cfg(feature = "magic-dns")]
pub(crate) fn zone_set(base_zone: &str) -> Vec<String> {
    vec![base_zone.to_owned(), internal_service_zone(base_zone)]
}

pub static MAGIC_DNS_INSTANCE_ADDR: &str = "tcp://127.0.0.1:49813";
pub static MAGIC_DNS_INSTANCE_SOCKET_ADDR: &str = "127.0.0.1:49813";
pub static MAGIC_DNS_FAKE_IP: &str = "100.100.100.101";
pub use easytier_core::config::toml::DEFAULT_ET_DNS_ZONE;

#[cfg(target_os = "linux")]
pub fn recover_system_dns_at_startup() -> std::io::Result<()> {
    #[cfg(all(feature = "magic-dns", feature = "tun"))]
    system_config::resolv_conf::ResolvConfConfigurator::recover_at_startup(
        "/etc/resolv.conf".into(),
    )?;
    Ok(())
}

#[cfg(all(test, feature = "magic-dns"))]
mod internal_service_zone_tests {
    use super::{internal_service_zone, zone_set};

    #[test]
    fn internal_namespace_follows_the_configured_base_zone() {
        assert_eq!(internal_service_zone("et.net."), "internal.et.net.");
        assert_eq!(
            internal_service_zone("example.test."),
            "internal.example.test."
        );
    }

    #[test]
    fn both_zones_stay_authoritative() {
        assert_eq!(
            zone_set("et.net."),
            vec!["et.net.".to_owned(), "internal.et.net.".to_owned()]
        );
    }
}
