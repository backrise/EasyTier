//! Standalone EasyTier + embedded SSH server.
//!
//! This binary deliberately has no `TcpListener::bind` for the overlay SSH
//! service. The node is composed first, the SSH adapter is registered as a
//! generic Internal Service, and the core's Virtual TCP listener owns port 22
//! on the node's virtual address.

use std::{path::PathBuf, sync::Arc};

use anyhow::Context as _;
use clap::Parser;
use easytier::{
    common::config::{NetworkIdentity, PeerConfig},
    instance::{
        factory::{NativeCoreInstance, NativeInstanceFactory},
        ssh::{SshAuthPolicy, SshHostKey, SshService, SshServiceConfig},
    },
};
use easytier_core::config::toml::{ConfigLoader as _, TomlConfig};
use easytier_core::instance::manager::InstanceFactory;

#[derive(Debug, Parser)]
#[command(
    name = "easytier-sshd",
    about = "EasyTier node with an SSH Internal Service on virtual TCP/22"
)]
struct Args {
    /// EasyTier network name.
    #[arg(long, env = "ET_NETWORK_NAME", default_value = "default")]
    network_name: String,
    /// EasyTier network secret.
    #[arg(long, env = "ET_NETWORK_SECRET", default_value = "")]
    network_secret: String,
    /// Node hostname; DNS publishes <hostname>.<zone> and
    /// <hostname>.internal.<zone>.
    #[arg(long, env = "ET_HOSTNAME")]
    hostname: Option<String>,
    /// Virtual IPv4 address in CIDR notation, e.g. 10.126.0.2/24.
    #[arg(long, env = "ET_IPV4")]
    ipv4: Option<cidr::Ipv4Inet>,
    /// EasyTier peer/listener config, accepted in the same URL form as the
    /// normal core binary. Repeat for multiple endpoints/listeners.
    #[arg(long = "peer", env = "ET_PEER")]
    peers: Vec<String>,
    #[arg(long = "listener", env = "ET_LISTENER")]
    listeners: Vec<String>,
    /// Configurable Magic DNS base zone. Defaults to et.net.; Internal Service
    /// names are derived as <hostname>.internal.<this-zone>.
    #[arg(long, env = "ET_TLD_DNS_ZONE", default_value = "et.net.")]
    tld_dns_zone: String,
    /// Virtual port used by the SSH Internal Service.
    #[arg(long, default_value_t = 22)]
    ssh_port: u16,
    /// Password for user `root`. At least this or an authorized key is needed.
    #[arg(long, env = "ET_SSH_PASSWORD")]
    ssh_password: Option<String>,
    /// OpenSSH authorized_keys file.
    #[arg(long, env = "ET_SSH_AUTHORIZED_KEYS")]
    ssh_authorized_keys: Option<PathBuf>,
    /// One authorized_keys line. Repeat for more keys.
    #[arg(long = "ssh-authorized-key")]
    ssh_authorized_key: Vec<String>,
    /// Deterministically derive the Ed25519 host key from this seed.
    #[arg(
        long,
        env = "ET_SSH_HOST_KEY_SEED",
        conflicts_with = "ssh_host_key_file"
    )]
    ssh_host_key_seed: Option<String>,
    /// OpenSSH private host key file. Takes precedence over the seed.
    #[arg(
        long,
        env = "ET_SSH_HOST_KEY_FILE",
        conflicts_with = "ssh_host_key_seed"
    )]
    ssh_host_key_file: Option<PathBuf>,
    /// Where a generated host key is persisted when no file/seed is supplied.
    #[arg(long, env = "ET_SSH_STATE_DIR")]
    ssh_state_dir: Option<PathBuf>,
    /// Expose only this subtree to SFTP/SCP.
    #[arg(long, env = "ET_SSH_SFTP_ROOT")]
    ssh_sftp_root: Option<PathBuf>,
    /// Shell executable for interactive sessions.
    #[arg(long, env = "ET_SSH_SHELL")]
    ssh_shell: Option<String>,
    /// Do not bind a real EasyTier listener; useful for Android no-root mode
    /// where a peer connects through an existing relay/listener configuration.
    #[arg(long, default_value_t = false)]
    no_listener: bool,
    /// Console log level; `off` keeps the process silent.
    #[arg(long, env = "ET_CONSOLE_LOG_LEVEL", default_value = "info")]
    console_log_level: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    // A daemon with no logging cannot be operated; `off` is the explicit
    // opt-out and every target is logged, because this process owns it all.
    if args.console_log_level != "off" {
        easytier::common::log::init_console_at_level(args.console_log_level.parse()?)?;
    }
    let instance = compose_instance(&args)?;

    let default_host_key = args
        .ssh_state_dir
        .as_deref()
        .map(|dir| dir.join("easytier_sshd_ed25519"));
    let host_key = SshHostKey::resolve(
        args.ssh_host_key_file.as_deref(),
        args.ssh_host_key_seed.as_deref(),
        default_host_key.as_deref(),
    )?;
    tracing::info!(
        source = host_key.source(),
        fingerprint = host_key.fingerprint(),
        "SSH host key ready"
    );

    let auth = SshAuthPolicy::new(
        args.ssh_password,
        args.ssh_authorized_keys.as_deref(),
        &args.ssh_authorized_key,
    )?;
    let port = args.ssh_port;
    let mut ssh_config = SshServiceConfig::new(host_key, auth);
    ssh_config.port = port;
    ssh_config.sftp_root = args.ssh_sftp_root;
    if let Some(shell) = args.ssh_shell {
        ssh_config.shell = shell;
    }
    let ssh = Arc::new(SshService::new(ssh_config));
    // Registration happens while the node is stopped, which is when the
    // listener set is decided.
    instance.register_internal_service(port, ssh.clone())?;

    instance.start().await.context("start EasyTier node")?;
    tracing::info!(
        port = ssh.port(),
        "SSH Internal Service is available on the node virtual address"
    );
    tokio::signal::ctrl_c().await?;
    instance.stop().await;
    Ok(())
}

fn compose_instance(args: &Args) -> anyhow::Result<Arc<NativeCoreInstance>> {
    let config = TomlConfig::default();
    config.set_network_identity(NetworkIdentity::new(
        args.network_name.clone(),
        args.network_secret.clone(),
    ));
    config.set_hostname(args.hostname.clone());
    config.set_ipv4(args.ipv4);
    config.set_peers(
        args.peers
            .iter()
            .map(|peer| {
                Ok(PeerConfig {
                    uri: peer.parse()?,
                    peer_public_key: None,
                })
            })
            .collect::<Result<Vec<_>, anyhow::Error>>()?,
    );
    if !args.no_listener {
        config.set_listeners(
            args.listeners
                .iter()
                .map(|listener| listener.parse())
                .collect::<Result<Vec<_>, _>>()?,
        );
    } else {
        config.set_listeners(Vec::new());
    }
    let mut flags = config.get_flags();
    flags.tld_dns_zone = args.tld_dns_zone.clone();
    flags.no_tun = true;
    flags.use_smoltcp = true;
    config.set_flags(flags);

    let factory =
        NativeInstanceFactory::new(easytier_core::process_runtime::CoreProcessRuntime::new());
    factory
        .create(config, ())
        .map_err(|error| anyhow::anyhow!(error))
}
