//! Embedded SSH server exposed as an EasyTier Internal Service.
//!
//! This is the first consumer of `easytier-core`'s generic Internal Service
//! namespace: the listener is the node's own virtual TCP address, never a host
//! socket, and every forwarded connection is dialed through the same virtual
//! data plane. Nothing here reaches into routing, peers, or the overlay
//! implementation.

mod auth;
pub use auth::SshAuthPolicy;
mod host_key;
mod sftp;
mod shell;
mod ssh_service;

#[cfg(test)]
mod e2e_tests;

pub use host_key::SshHostKey;
pub use ssh_service::{SshService, SshServiceConfig};
