//! The embedded SSH server as an EasyTier Internal Service.
//!
//! [`SshService`] implements `InternalService`, so its listener is the node's
//! virtual TCP address and there is no host socket for overlay clients. It
//! serves a full SSH server: authentication, shell, exec, PTY, SFTP/SCP, and
//! `-L`/`-R`/`-D` forwarding, every forwarded connection going back out through
//! the same virtual data plane.

use std::{collections::HashMap, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use anyhow::Context as _;
use easytier_core::gateway::internal_service::{InternalService, InternalServiceContext};
use easytier_core::gateway::{DataPlaneTcpListener, DataPlaneTcpStream};
use easytier_core::instance::CoreInstanceHost;
use russh::{
    Channel, ChannelId, Pty, Sig,
    server::{Auth, Msg, Session, run_stream},
};
use tokio::{io::AsyncWriteExt as _, sync::Mutex};
use tokio_util::sync::CancellationToken;

use super::{
    auth::SshAuthPolicy,
    host_key::SshHostKey,
    sftp::SftpSession,
    shell::{
        CommandControl, RunningCommand, ShellRequest, resolve_default_shell, spawn_with_pipes,
        spawn_with_pty,
    },
};

/// Virtual port the SSH service binds by default.
pub const DEFAULT_SSH_PORT: u16 = 22;

/// Static configuration for one embedded SSH server.
pub struct SshServiceConfig {
    /// Virtual port this service binds on the node's own address.
    pub port: u16,
    pub host_key: SshHostKey,
    pub auth: SshAuthPolicy,
    /// Login user name accepted by this server.
    pub user: String,
    /// Root directory for SFTP sessions; `None` exposes the whole filesystem
    /// the process can already reach.
    pub sftp_root: Option<PathBuf>,
    /// Shell used for interactive sessions when the client asks for one.
    pub shell: String,
    /// Extra environment applied to every spawned command.
    pub command_env: HashMap<String, String>,
    /// Allows `ssh -R` to bind additional virtual ports.
    pub allow_remote_forward: bool,
}

impl SshServiceConfig {
    pub fn new(host_key: SshHostKey, auth: SshAuthPolicy) -> Self {
        Self {
            port: DEFAULT_SSH_PORT,
            host_key,
            auth,
            user: "root".to_owned(),
            sftp_root: None,
            shell: resolve_default_shell(),
            command_env: HashMap::new(),
            allow_remote_forward: true,
        }
    }
}

/// The SSH Internal Service.
pub struct SshService {
    config: Arc<SshServiceConfig>,
}

impl SshService {
    pub fn new(config: SshServiceConfig) -> Self {
        Self {
            config: Arc::new(config),
        }
    }

    pub fn port(&self) -> u16 {
        self.config.port
    }

    /// Builds the russh server configuration shared by every connection.
    fn server_config(&self) -> Arc<russh::server::Config> {
        let mut methods = russh::MethodSet::empty();
        if self.config.auth.password_enabled() {
            methods.push(russh::MethodKind::Password);
        }
        if self.config.auth.public_key_enabled() {
            methods.push(russh::MethodKind::PublicKey);
        }

        Arc::new(russh::server::Config {
            // A fast rejection keeps an interactive `ssh` from pausing before
            // it learns which methods are available.
            auth_rejection_time: Duration::from_millis(300),
            auth_rejection_time_initial: Some(Duration::from_millis(0)),
            methods,
            keys: vec![self.config.host_key.key().clone()],
            inactivity_timeout: Some(Duration::from_secs(3600)),
            ..Default::default()
        })
    }
}

#[async_trait::async_trait]
impl<H> InternalService<H> for SshService
where
    H: CoreInstanceHost,
{
    fn name(&self) -> &str {
        "ssh"
    }

    async fn serve(
        &self,
        stream: DataPlaneTcpStream,
        peer_addr: SocketAddr,
        context: InternalServiceContext<H>,
    ) -> anyhow::Result<()> {
        let session = SshSession::new(self.config.clone(), context);
        let cancel = session.cancel.clone();
        tracing::debug!(%peer_addr, "ssh session started");
        // `run_stream` accepts any AsyncRead + AsyncWrite, which is what makes
        // serving SSH directly over the virtual data plane possible.
        let running = match run_stream(self.server_config(), stream, session).await {
            Ok(running) => running,
            Err(error) => {
                cancel.cancel();
                return Err(error);
            }
        };
        let result = running.await;
        // Ending the SSH session must also end every child process and
        // forwarded listener it created.
        cancel.cancel();
        tracing::debug!(%peer_addr, "ssh session finished");
        result
    }
}

/// PTY settings that arrive before the command they belong to.
///
/// `ssh -t` sends the PTY request before the shell/exec request, so the
/// settings must be remembered per channel until the command is launched.
struct PendingPty {
    term: String,
    cols: u16,
    rows: u16,
}

/// Per-connection SSH handler.
struct SshSession<H>
where
    H: CoreInstanceHost,
{
    config: Arc<SshServiceConfig>,
    context: InternalServiceContext<H>,
    /// Session channels that were opened but not yet consumed by a request.
    channels: Mutex<HashMap<ChannelId, Channel<Msg>>>,
    /// Running commands, so resize and signal requests can reach them.
    commands: Mutex<HashMap<ChannelId, CommandControl>>,
    /// PTY settings received before the command that uses them.
    pending_pty: Mutex<HashMap<ChannelId, PendingPty>>,
    /// `ssh -R` ports currently bound on the node's own virtual address.
    port_forwards: Mutex<HashMap<u32, CancellationToken>>,
    /// The authenticated user, used only for logging.
    authenticated_user: Option<String>,
    cancel: CancellationToken,
}

impl<H> SshSession<H>
where
    H: CoreInstanceHost,
{
    fn new(config: Arc<SshServiceConfig>, context: InternalServiceContext<H>) -> Self {
        Self {
            config,
            context,
            channels: Mutex::new(HashMap::new()),
            commands: Mutex::new(HashMap::new()),
            pending_pty: Mutex::new(HashMap::new()),
            port_forwards: Mutex::new(HashMap::new()),
            authenticated_user: None,
            cancel: CancellationToken::new(),
        }
    }

    /// Starts a shell or exec request, with a PTY when the client asked for one.
    ///
    /// `channel_success` is sent only once the process really started, so a
    /// client sees a real failure instead of a channel that dies silently.
    async fn spawn_command(
        &mut self,
        channel_id: ChannelId,
        session: &mut Session,
        command: Option<&str>,
    ) -> Result<(), anyhow::Error> {
        let Some(channel) = self.channels.lock().await.remove(&channel_id) else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        let pty = self.pending_pty.lock().await.remove(&channel_id);

        let request = self.build_shell_request(command, pty.as_ref().map(|pty| pty.term.as_str()));
        let spawned = match &pty {
            Some(pty) => spawn_with_pty(&request, &pty.term, pty.rows, pty.cols),
            None => spawn_with_pipes(&request, None),
        };
        let command = match spawned {
            Ok(command) => command,
            Err(error) => {
                tracing::warn!(%error, ?request, "ssh failed to start command");
                session.channel_failure(channel_id)?;
                return Ok(());
            }
        };

        session.channel_success(channel_id)?;
        tracing::debug!(
            user = self.authenticated_user.as_deref().unwrap_or_default(),
            program = %request.program,
            "ssh command started"
        );
        self.commands
            .lock()
            .await
            .insert(channel_id, command.control());

        let cancel = self.cancel.clone();
        tokio::spawn(drive_channel(channel, command, cancel));
        Ok(())
    }

    /// Resolves the command to run for a shell or exec request.
    fn build_shell_request(&self, command: Option<&str>, term: Option<&str>) -> ShellRequest {
        let mut env = self
            .config
            .command_env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<Vec<_>>();
        if let Some(term) = term {
            env.push(("TERM".to_owned(), term.to_owned()));
        }
        match command.filter(|command| !command.trim().is_empty()) {
            // A non-interactive exec is parsed as a command line: `ssh host
            // "uname -a"` sends one string, and the server must run it the way
            // the client's own shell would have.
            Some(command) => {
                let mut parts = super::shell::split_command_line(command);
                let program = parts.remove(0);
                ShellRequest {
                    program,
                    args: parts,
                    env,
                    cwd: None,
                }
            }
            None => ShellRequest {
                program: self.config.shell.clone(),
                args: Vec::new(),
                env,
                cwd: None,
            },
        }
    }

    /// Dials a forward target through the virtual data plane.
    async fn dial(&self, host: &str, port: u32) -> anyhow::Result<DataPlaneTcpStream> {
        let port = u16::try_from(port).context("forwarded port out of range")?;
        // A forward target is named by an overlay IPv4 address. The data plane
        // supports IPv4 overlay destinations only, and a name is reported
        // rather than silently dialed on the host network, which is exactly the
        // leak the Internal Service design exists to avoid.
        let ip: std::net::Ipv4Addr = host
            .parse()
            .with_context(|| format!("forward target {host} is not a virtual IPv4 address"))?;
        self.context
            .connect(SocketAddr::new(ip.into(), port))
            .await
            .map_err(Into::into)
    }
}

impl<H> russh::server::Handler for SshSession<H>
where
    H: CoreInstanceHost,
{
    type Error = anyhow::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if user != self.config.user || !self.config.auth.check_password(password) {
            tracing::debug!(user, "ssh password authentication rejected");
            return Ok(Auth::reject());
        }
        self.authenticated_user = Some(user.to_owned());
        Ok(Auth::Accept)
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        public_key: &russh::keys::ssh_key::PublicKey,
    ) -> Result<Auth, Self::Error> {
        if user != self.config.user || !self.config.auth.check_public_key(public_key) {
            tracing::debug!(user, "ssh public key authentication rejected");
            return Ok(Auth::reject());
        }
        self.authenticated_user = Some(user.to_owned());
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        self.channels.lock().await.insert(channel.id(), channel);
        Ok(true)
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        originator_address: &str,
        originator_port: u32,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        tracing::debug!(
            %host_to_connect,
            port_to_connect,
            %originator_address,
            originator_port,
            "ssh direct-tcpip forward requested"
        );
        // `-L` and `-D` both arrive here: the client asks the server to dial a
        // target, and the dial happens on the overlay, not on the host.
        let Ok(target) = self.dial(host_to_connect, port_to_connect).await else {
            return Ok(false);
        };
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            if let Err(error) = bridge(channel.into_stream(), target, cancel).await {
                tracing::debug!(%error, "ssh direct forward ended");
            }
        });
        Ok(true)
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name != "sftp" {
            session.channel_failure(channel_id)?;
            return Ok(());
        }
        let Some(channel) = self.channels.lock().await.remove(&channel_id) else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        session.channel_success(channel_id)?;

        // `russh_sftp::server::run` drives the channel for the rest of its
        // life, so the cancellation wrapper only decides when to stop.
        let handler = SftpSession::new(self.config.sftp_root.clone());
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = russh_sftp::server::run(channel.into_stream(), handler) => {}
            }
        });
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.spawn_command(channel, session, None).await
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let command = String::from_utf8_lossy(data).to_string();
        self.spawn_command(channel, session, Some(&command)).await
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        term: &str,
        col_width: u32,
        row_height: u32,
        // Pixel dimensions are accepted and ignored: the PTY is sized in
        // character cells, which is what programs read.
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.pending_pty.lock().await.insert(
            channel,
            PendingPty {
                term: term.to_owned(),
                cols: col_width as u16,
                rows: row_height as u16,
            },
        );
        session.channel_success(channel)?;
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        col_width: u32,
        row_height: u32,
        pix_width: u32,
        pix_height: u32,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(control) = self.commands.lock().await.get(&channel) {
            control.resize(
                row_height as u16,
                col_width as u16,
                pix_width as u16,
                pix_height as u16,
            );
        }
        Ok(())
    }

    async fn signal(
        &mut self,
        channel: ChannelId,
        signal: Sig,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        tracing::debug!(?signal, "ssh signal received");
        if let Some(control) = self.commands.lock().await.get(&channel)
            && matches!(
                signal,
                Sig::INT | Sig::TERM | Sig::KILL | Sig::QUIT | Sig::HUP
            )
        {
            // A terminating signal is delivered as termination; per-signal
            // delivery is not something an SSH signal request can express
            // portably.
            control.kill();
        }
        Ok(())
    }

    async fn tcpip_forward(
        &mut self,
        address: &str,
        port: &mut u32,
        session: &mut Session,
    ) -> Result<bool, Self::Error> {
        if !self.config.allow_remote_forward {
            return Ok(false);
        }
        // `ssh -R 8080:host:80` makes the *node* listen: the listener is bound on
        // the node's own virtual address, so any overlay peer can reach it
        // without a host socket appearing anywhere.
        let listener = match self.context.bind(*port as u16).await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(%address, port = *port, ?error, "ssh remote forward bind failed");
                return Ok(false);
            }
        };
        let bound = listener.local_addr().port();
        *port = u32::from(bound);

        let cancel = CancellationToken::new();
        self.port_forwards
            .lock()
            .await
            .insert(u32::from(bound), cancel.clone());
        tracing::info!(%address, port = bound, "ssh remote forward bound on virtual address");

        let handle = session.handle();
        let session_cancel = self.cancel.clone();
        let label = format!("{address}:{bound}");
        tokio::spawn(async move {
            accept_remote_forward(listener, handle, session_cancel, cancel, label).await;
        });
        Ok(true)
    }

    async fn cancel_tcpip_forward(
        &mut self,
        _address: &str,
        port: u32,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        if let Some(cancel) = self.port_forwards.lock().await.remove(&port) {
            cancel.cancel();
            return Ok(true);
        }
        Ok(false)
    }
}

/// Serves an `ssh -R` listener: each accepted connection becomes a channel the
/// SSH client forwards to the destination it configured locally.
async fn accept_remote_forward(
    mut listener: DataPlaneTcpListener,
    handle: russh::server::Handle,
    session_cancel: CancellationToken,
    forward_cancel: CancellationToken,
    label: String,
) {
    loop {
        let accepted = tokio::select! {
            _ = session_cancel.cancelled() => break,
            _ = forward_cancel.cancelled() => break,
            accepted = listener.accept() => accepted,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                if session_cancel.is_cancelled() || forward_cancel.is_cancelled() {
                    break;
                }
                tracing::debug!(%label, %error, "remote forward accept failed");
                continue;
            }
        };
        // The client is told to open a channel for this connection; the
        // connected address is the node's own virtual address.
        let local = listener.local_addr();
        let channel = handle
            .channel_open_forwarded_tcpip(
                local.ip().to_string(),
                u32::from(local.port()),
                peer.ip().to_string(),
                u32::from(peer.port()),
            )
            .await;
        let channel = match channel {
            Ok(channel) => channel,
            Err(error) => {
                tracing::debug!(%label, %error, "ssh client refused a forwarded channel");
                continue;
            }
        };
        let cancel = forward_cancel.clone();
        let session_label = label.clone();
        tokio::spawn(async move {
            if let Err(error) = bridge(channel.into_stream(), stream, cancel).await {
                tracing::debug!(label = %session_label, %error, "remote forward session ended");
            }
        });
    }
    tracing::info!(%label, "ssh remote forward listener stopped");
}

/// Drives one shell/exec channel: process stdin from the channel, process
/// stdout and stderr back to the channel, then report the exit status.
///
/// The three directions are driven concurrently on purpose: a process that
/// fills its output buffer would otherwise deadlock against a client that is
/// still sending input.
async fn drive_channel(
    channel: Channel<Msg>,
    mut command: RunningCommand,
    cancel: CancellationToken,
) {
    let (mut read_half, write_half) = channel.split();
    let mut channel_reader = read_half.make_reader();

    let mut stdin = command.take_stdin();
    let mut stdout = command.take_stdout();
    let mut stderr = command.take_stderr();

    let input = async {
        if let Some(stdin) = stdin.as_mut() {
            let _ = tokio::io::copy(&mut channel_reader, stdin).await;
            // Dropping the writer is what delivers EOF to the child.
            let _ = stdin.shutdown().await;
        }
    };
    let output = async {
        match (stdout.as_mut(), stderr.as_mut()) {
            (Some(out), Some(err)) => {
                let _ = tokio::join!(write_half.data(out), write_half.extended_data(1, err));
            }
            (Some(out), None) => {
                let _ = write_half.data(out).await;
            }
            (None, Some(err)) => {
                let _ = write_half.extended_data(1, err).await;
            }
            (None, None) => {}
        }
    };

    let exit_status = tokio::select! {
        _ = cancel.cancelled() => {
            command.control().kill();
            command.wait_exit_status().await
        }
        _ = input => command.wait_exit_status().await,
        _ = output => {
            // The client closed its output; the process may still be running,
            // so keep waiting for it while still honouring cancellation.
            tokio::select! {
                _ = cancel.cancelled() => {
                    command.control().kill();
                    command.wait_exit_status().await
                }
                code = command.wait_exit_status() => code,
            }
        }
    };

    let _ = write_half.exit_status(exit_status as u32).await;
    let _ = write_half.eof().await;
    let _ = write_half.close().await;
}

/// Splits a bidirectional pair and copies in both directions until either ends.
async fn bridge<A, B>(a: A, b: B, cancel: CancellationToken) -> anyhow::Result<()>
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    B: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut a_read, mut a_write) = tokio::io::split(a);
    let (mut b_read, mut b_write) = tokio::io::split(b);
    tokio::select! {
        _ = cancel.cancelled() => {}
        result = tokio::io::copy(&mut a_read, &mut b_write) => {
            result?;
            let _ = b_write.shutdown().await;
        }
        result = tokio::io::copy(&mut b_read, &mut a_write) => {
            result?;
            let _ = a_write.shutdown().await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One public key used where a test needs public-key auth configured.
    const SAMPLE_KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILagOJFgwaMNhBWQINinKOXmqS4Gh5NgxgriXwdOoINJ test@example";

    fn service(auth: SshAuthPolicy) -> SshService {
        let host_key =
            SshHostKey::resolve(None, Some("ssh-service-unit-seed"), None).expect("host key");
        SshService::new(SshServiceConfig::new(host_key, auth))
    }

    #[test]
    fn advertised_auth_methods_match_the_configured_credentials() {
        // The method set is a protocol offer, not a policy check: a method that
        // is advertised but not configured only wastes a client round trip, and
        // one that is configured but not advertised makes the credential
        // unusable.
        let password_only = service(SshAuthPolicy::new(Some("pw".to_owned()), None, &[]).unwrap());
        let config = password_only.server_config();
        assert!(config.methods.contains(&russh::MethodKind::Password));
        assert!(!config.methods.contains(&russh::MethodKind::PublicKey));

        let key_only = service(SshAuthPolicy::new(None, None, &[SAMPLE_KEY.to_owned()]).unwrap());
        let config = key_only.server_config();
        assert!(config.methods.contains(&russh::MethodKind::PublicKey));
        assert!(!config.methods.contains(&russh::MethodKind::Password));
    }

    #[test]
    fn the_configured_host_key_is_the_one_offered() {
        let host_key =
            SshHostKey::resolve(None, Some("ssh-service-unit-seed"), None).expect("host key");
        let expected = host_key.fingerprint();
        let service = SshService::new(SshServiceConfig::new(
            host_key,
            SshAuthPolicy::new(Some("pw".to_owned()), None, &[]).unwrap(),
        ));

        let keys = service.server_config().keys.clone();
        assert_eq!(keys.len(), 1);
        assert_eq!(
            keys[0]
                .fingerprint(russh::keys::ssh_key::HashAlg::Sha256)
                .to_string(),
            expected
        );
    }

    #[test]
    fn the_service_reports_the_port_it_was_configured_with() {
        // Port 22 is a default, not a constant: the registry binds whatever the
        // configuration says.
        let mut config = SshServiceConfig::new(
            SshHostKey::resolve(None, Some("ssh-service-unit-seed"), None).unwrap(),
            SshAuthPolicy::new(Some("pw".to_owned()), None, &[]).unwrap(),
        );
        assert_eq!(config.port, DEFAULT_SSH_PORT);

        config.port = 2222;
        assert_eq!(SshService::new(config).port(), 2222);
    }
}
