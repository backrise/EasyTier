//! End-to-end SSH tests over the virtual network.
//!
//! These compose two real native instances connected by a Ring tunnel and put a
//! real SSH client on one side and the embedded SSH Internal Service on the
//! other. The client connects to the *virtual* address of the serving node, so
//! what is verified is the whole path:
//!
//! client -> Virtual TCP -> Internal Service (SSH) -> shell/exec/SFTP
//!
//! A host socket is never involved; only the Ring tunnel between the two
//! in-process nodes exists.

use std::{sync::Arc, time::Duration};

use easytier_core::{config::toml::TomlConfig, process_runtime::CoreProcessRuntime};
use russh::{
    ChannelMsg, client,
    keys::{PrivateKeyWithHashAlg, ssh_key},
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::{
    common::config::{ConfigLoader as _, NetworkIdentity},
    instance::{
        ssh::{SshAuthPolicy, SshHostKey, SshService, SshServiceConfig},
        test_instance::TestInstance as Instance,
    },
    tunnel::common::tests::wait_for_condition,
};

const PASSWORD: &str = "e2e-password";

/// Host key seed shared by the test server and its assertions.
const HOST_KEY_SEED: &str = "e2e-host-key-seed";

/// Builds one instance with a virtual address and no host listeners; peers are
/// added through Ring tunnels instead.
fn instance_config(name: &str, ipv4: &str) -> TomlConfig {
    let config = TomlConfig::default();
    config.set_network_identity(NetworkIdentity::new(
        "ssh-e2e".to_owned(),
        "ssh-e2e-secret".to_owned(),
    ));
    config.set_hostname(Some(name.to_owned()));
    config.set_ipv4(Some(ipv4.parse().unwrap()));
    config.set_listeners(Vec::new());
    // No TUN: the virtual network lives inside the process, which is also what
    // the Android deployment does.
    let mut flags = config.get_flags();
    flags.no_tun = true;
    flags.use_smoltcp = true;
    config.set_flags(flags);
    config
}

/// Registers the embedded SSH server on `instance` before it starts.
///
/// Port zero asks the data plane for a free virtual port, which keeps parallel
/// tests from colliding on port 22.
async fn register_ssh(instance: &Instance, auth: SshAuthPolicy) {
    let host_key =
        SshHostKey::resolve(None, Some(HOST_KEY_SEED), None).expect("derive test host key");
    let config = SshServiceConfig::new(host_key, auth);
    assert_eq!(config.port, 22, "the default port is the SSH one");
    let service = Arc::new(SshService::new(config));
    instance
        .get_core_instance()
        .register_internal_service(0, service)
        .expect("register ssh service");
}

/// One serving node and one client node in the same overlay, with password
/// authentication configured on the server.
async fn pair() -> (Instance, Instance, u16) {
    let auth = SshAuthPolicy::new(Some(PASSWORD.to_owned()), None, &[]).expect("auth policy");
    pair_with_auth(auth).await
}

/// The same overlay as [`pair`], with public-key authentication configured.
async fn pair_with_public_key_auth() -> (Instance, Instance, u16, russh::keys::PrivateKey) {
    let key = authorized_key_pair();
    let line = key
        .public_key()
        .to_openssh()
        .expect("encode the public key");
    let auth = SshAuthPolicy::new(None, None, &[line]).expect("auth policy");
    let (server, client, port) = pair_with_auth(auth).await;
    (server, client, port, key)
}

/// One serving node and one client node in the same overlay.
async fn pair_with_auth(auth: SshAuthPolicy) -> (Instance, Instance, u16) {
    let process_runtime = CoreProcessRuntime::new();
    let mut server = Instance::new_with_process_runtime(
        instance_config("ssh-server", "10.126.126.1/24"),
        process_runtime.clone(),
    );
    let mut client = Instance::new_with_process_runtime(
        instance_config("ssh-client", "10.126.126.2/24"),
        process_runtime.clone(),
    );

    register_ssh(&server, auth).await;
    server.run().await.expect("start server node");
    client.run().await.expect("start client node");

    // Peers are joined through the in-process Ring tunnel registry, so no host
    // listener is needed on either side.
    let listener = server
        .get_core_instance()
        .running_listeners()
        .into_iter()
        .find(|url| url.scheme() == "ring")
        .expect("server node has no Ring listener");
    client
        .get_core_instance()
        .add_connector(listener)
        .expect("client could not join the server");
    let server_peer_id = server.get_core_instance().peer_id();

    wait_for_condition(
        || async {
            client
                .get_core_instance()
                .route_snapshots()
                .await
                .iter()
                .any(|route| route.peer_id == server_peer_id && route.ipv4_addr.is_some())
        },
        Duration::from_secs(10),
    )
    .await;

    // A port of zero becomes a real port once the data plane binds it.
    let bound = server
        .get_core_instance()
        .internal_service_listeners()
        .into_iter()
        .find(|listener| listener.service == "ssh")
        .and_then(|listener| listener.local_addr)
        .expect("ssh internal service should be bound")
        .port();
    assert_ne!(bound, 0);

    (server, client, bound)
}

struct AcceptAnyHostKey;

impl client::Handler for AcceptAnyHostKey {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &ssh_key::PublicKey,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

/// Opens an authenticated SSH session to `virtual_ip:port` through `client`.
async fn connect(
    client: &Instance,
    virtual_ip: &str,
    port: u16,
) -> russh::client::Handle<AcceptAnyHostKey> {
    // The SSH client is handed the instance's own virtual TCP stream, so the
    // whole SSH session travels over the overlay and never over a host socket.
    let stream = client
        .get_core_instance()
        .data_plane_tcp_connect(
            format!("{virtual_ip}:{port}").parse().unwrap(),
            Duration::from_secs(10),
        )
        .await
        .expect("connect to the virtual ssh port");

    let config = Arc::new(client::Config {
        inactivity_timeout: Some(Duration::from_secs(30)),
        ..Default::default()
    });
    let mut session = client::connect_stream(config, stream, AcceptAnyHostKey)
        .await
        .expect("ssh handshake over the virtual network");
    let accepted = session
        .authenticate_password("root", PASSWORD)
        .await
        .expect("password authentication");
    assert!(accepted.success(), "password authentication was rejected");
    session
}

#[tokio::test]
async fn ssh_exec_over_the_virtual_address_returns_output_and_status() {
    let (server, client, port) = pair().await;

    let session = connect(&client, "10.126.126.1", port).await;
    let mut channel = session
        .channel_open_session()
        .await
        .expect("open ssh session channel");
    channel
        .exec(true, "echo ssh-works")
        .await
        .expect("exec request");

    let mut stdout = String::new();
    let mut status = None;
    while let Some(message) = channel.wait().await {
        match message {
            ChannelMsg::Data { data } => {
                stdout.push_str(&String::from_utf8_lossy(&data));
            }
            ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
            _ => {}
        }
    }
    assert_eq!(stdout.trim(), "ssh-works");
    assert_eq!(status, Some(0), "exec should report a zero exit status");

    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
    server.get_core_instance().stop().await;
    client.get_core_instance().stop().await;
}

#[tokio::test]
async fn ssh_wrong_password_is_rejected_over_the_virtual_address() {
    let (server, client, port) = pair().await;

    let stream = client
        .get_core_instance()
        .data_plane_tcp_connect(
            format!("10.126.126.1:{port}").parse().unwrap(),
            Duration::from_secs(10),
        )
        .await
        .expect("connect to the virtual ssh port");
    let config = Arc::new(client::Config::default());
    let mut session = client::connect_stream(config, stream, AcceptAnyHostKey)
        .await
        .expect("ssh handshake");
    let accepted = session
        .authenticate_password("root", "wrong-password")
        .await
        .expect("password authentication attempt");
    assert!(!accepted.success(), "a wrong password must not be accepted");

    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
    server.get_core_instance().stop().await;
    client.get_core_instance().stop().await;
}

#[tokio::test]
async fn sftp_subsystem_over_the_virtual_address_lists_the_root() {
    let (server, client, port) = pair().await;

    let session = connect(&client, "10.126.126.1", port).await;
    // `russh_sftp::client` speaks the SFTP subsystem, which is also what modern
    // `scp` uses.
    let channel = session
        .channel_open_session()
        .await
        .expect("open ssh session channel");
    channel
        .request_subsystem(true, "sftp")
        .await
        .expect("request the sftp subsystem");
    let sftp = russh_sftp::client::SftpSession::new(channel.into_stream())
        .await
        .expect("start the sftp client");

    // The root directory always exists and always has entries on any host the
    // daemon can run on, so it is a stable thing to list.
    let entries = sftp
        .read_dir("/".to_owned())
        .await
        .expect("list the sftp root");
    assert!(entries.count() > 0, "the sftp root should not be empty");
    sftp.close().await.expect("close the sftp session");

    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
    server.get_core_instance().stop().await;
    client.get_core_instance().stop().await;
}

#[tokio::test]
async fn sftp_can_write_and_read_a_file_over_the_virtual_address() {
    let (server, client, port) = pair().await;

    // No `sftp_root` is configured, so the session reaches the filesystem the
    // daemon process already has; the test uses its own temporary directory.
    let dir = tempfile::tempdir().expect("temp dir for the sftp file");
    let path = dir.path().join("easytier-ssh-sftp.txt");

    let session = connect(&client, "10.126.126.1", port).await;
    let channel = session
        .channel_open_session()
        .await
        .expect("open ssh session channel");
    channel
        .request_subsystem(true, "sftp")
        .await
        .expect("request the sftp subsystem");
    let sftp = russh_sftp::client::SftpSession::new(channel.into_stream())
        .await
        .expect("start the sftp client");

    let path = path.to_string_lossy().replace('\\', "/");
    let mut file = sftp
        .create(path.clone())
        .await
        .expect("create a remote file");
    file.write_all(b"sftp-over-easytier").await.expect("write");
    file.shutdown().await.expect("flush the file");

    let mut contents = Vec::new();
    let mut file = sftp.open(path.clone()).await.expect("open the file back");
    file.read_to_end(&mut contents).await.expect("read");
    assert_eq!(contents, b"sftp-over-easytier");

    sftp.remove_file(path).await.expect("remove the file");
    sftp.close().await.expect("close the sftp session");

    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
    server.get_core_instance().stop().await;
    client.get_core_instance().stop().await;
}

#[tokio::test]
async fn a_second_connection_observes_the_same_host_identity() {
    let (server, client, port) = pair().await;
    let expected = SshHostKey::resolve(None, Some(HOST_KEY_SEED), None)
        .unwrap()
        .fingerprint();

    // Two independent sessions must present one host identity, otherwise every
    // reconnect would trip a host-key mismatch on a real client.
    for _ in 0..2 {
        let stream = client
            .get_core_instance()
            .data_plane_tcp_connect(
                format!("10.126.126.1:{port}").parse().unwrap(),
                Duration::from_secs(10),
            )
            .await
            .expect("connect to the virtual ssh port");
        // `check_server_key` is where a client learns the host identity.
        let seen = Arc::new(std::sync::Mutex::new(None));
        let session = russh::client::connect_stream(
            Arc::new(client::Config::default()),
            stream,
            RecordingHostKey {
                captured: seen.clone(),
            },
        )
        .await
        .expect("ssh handshake");
        let fingerprint = seen.lock().unwrap().clone().expect("host key seen");
        assert_eq!(fingerprint, expected);
        let _ = session
            .disconnect(russh::Disconnect::ByApplication, "", "")
            .await;
    }

    server.get_core_instance().stop().await;
    client.get_core_instance().stop().await;
}

/// Records the host key the server presented, then accepts it.
struct RecordingHostKey {
    captured: Arc<std::sync::Mutex<Option<String>>>,
}

impl client::Handler for RecordingHostKey {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &ssh_key::PublicKey,
    ) -> Result<bool, Self::Error> {
        *self.captured.lock().unwrap() = Some(
            server_public_key
                .fingerprint(ssh_key::HashAlg::Sha256)
                .to_string(),
        );
        Ok(true)
    }
}

/// `ssh -L` / `ssh -D`: the client asks the server to dial a virtual target.
#[tokio::test]
async fn direct_tcpip_forward_reaches_a_virtual_service() {
    let (server, client, port) = pair().await;

    // The target is a listener on the client's virtual address. The server
    // must reach it through the overlay, as an `ssh -L` connection does.
    let mut listener = client
        .get_core_instance()
        .data_plane_tcp_bind(10080, Duration::from_secs(10))
        .await
        .expect("bind the forward target on the client virtual address");
    let accept = tokio::spawn(async move {
        let (mut stream, _) = listener
            .accept()
            .await
            .expect("accept forwarded connection");
        let mut buf = [0u8; 5];
        stream
            .read_exact(&mut buf)
            .await
            .expect("read forwarded data");
        buf.reverse();
        stream.write_all(&buf).await.expect("write forwarded data");
        stream.flush().await.expect("flush forwarded data");
    });

    let session = connect(&client, "10.126.126.1", port).await;
    // This is exactly what `ssh -L` does per connection.
    let channel = session
        .channel_open_direct_tcpip("10.126.126.2", 10080, "127.0.0.1", 4321)
        .await
        .expect("open a direct-tcpip channel");
    let (mut read_half, write_half) = channel.split();
    let mut writer = write_half.make_writer();
    writer.write_all(b"hello").await.expect("write");
    writer.flush().await.expect("flush");
    let mut reader = read_half.make_reader();
    let mut echoed = [0u8; 5];
    reader
        .read_exact(&mut echoed)
        .await
        .expect("read the forwarded response");
    assert_eq!(&echoed, b"olleh");
    accept.await.expect("forward target task");

    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
    server.get_core_instance().stop().await;
    client.get_core_instance().stop().await;
}

/// `ssh -D`: a target that is not a virtual IPv4 address must be refused
/// instead of leaking to the host's resolver.
#[tokio::test]
async fn direct_tcpip_forward_refuses_a_non_virtual_target() {
    let (server, client, port) = pair().await;
    let session = connect(&client, "10.126.126.1", port).await;

    let opened = session
        .channel_open_direct_tcpip("example.com", 80, "127.0.0.1", 4321)
        .await;
    assert!(
        opened.is_err(),
        "a name must not be dialed on the host network"
    );

    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
    server.get_core_instance().stop().await;
    client.get_core_instance().stop().await;
}

/// `ssh -R`: the node listens on its own virtual address and hands each
/// connection back to the client over the SSH session.
#[tokio::test]
async fn remote_forward_binds_a_port_on_the_virtual_address() {
    let (server, client, port) = pair().await;

    let handler = ForwardRecordingClient::default();
    let forwarded = handler.forwarded.clone();
    let stream = client
        .get_core_instance()
        .data_plane_tcp_connect(
            format!("10.126.126.1:{port}").parse().unwrap(),
            Duration::from_secs(10),
        )
        .await
        .expect("connect to the virtual ssh port");
    let mut session =
        russh::client::connect_stream(Arc::new(client::Config::default()), stream, handler)
            .await
            .expect("ssh handshake");
    let accepted = session
        .authenticate_password("root", PASSWORD)
        .await
        .expect("password authentication");
    assert!(accepted.success());

    // Port zero asks the server for any free virtual port.
    let bound = session
        .tcpip_forward("10.126.126.1", 0)
        .await
        .expect("request a remote forward");
    assert_ne!(bound, 0, "the server must report the port it bound");

    // Any overlay peer can now reach the remote-forwarded port on the server's
    // virtual address: the port is bound to the virtual stack, not to the host.
    let mut dialed = client
        .get_core_instance()
        .data_plane_tcp_connect(
            format!("10.126.126.1:{bound}").parse().unwrap(),
            Duration::from_secs(10),
        )
        .await
        .expect("dial the remote-forwarded port");
    dialed.write_all(b"ping").await.expect("write");
    dialed.flush().await.expect("flush");

    // The client side of the forward must see the data, which proves the
    // listener handed the connection back through the SSH session.
    let observed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(data) = forwarded.lock().unwrap().clone() {
                return data;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the client never received the forwarded connection");
    assert_eq!(observed, b"ping");

    session
        .cancel_tcpip_forward("10.126.126.1", bound)
        .await
        .expect("cancel the remote forward");

    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
    server.get_core_instance().stop().await;
    client.get_core_instance().stop().await;
}

/// An interactive session: the client asks for a PTY and a shell.
///
/// Unix only: portable-pty drives ConPTY on Windows, and ConPTY waits for the
/// terminal to answer a cursor-position query before it will echo anything. A
/// test acting as the SSH client is not a terminal emulator, so it cannot
/// answer; a real OpenSSH client is, and does.
#[cfg(unix)]
#[tokio::test]
async fn shell_request_with_a_pty_starts_a_terminal() {
    let (server, client, port) = pair().await;
    let session = connect(&client, "10.126.126.1", port).await;

    let mut channel = session
        .channel_open_session()
        .await
        .expect("open ssh session channel");
    channel
        .request_pty(false, "xterm-256color", 100, 40, 0, 0, &[])
        .await
        .expect("request a pty");
    channel.request_shell(false).await.expect("request a shell");

    // A shell on a PTY echoes what it is given; the marker makes the assertion
    // independent of prompt configuration.
    let mut writer = channel.make_writer();
    writer
        .write_all(b"printf '\npty-ready\n'; exit\n")
        .await
        .expect("write to the shell");
    writer.flush().await.expect("flush the shell input");
    drop(writer);

    let output = tokio::time::timeout(Duration::from_secs(20), async {
        let mut collected = String::new();
        while let Some(message) = channel.wait().await {
            match message {
                ChannelMsg::Data { data } => {
                    collected.push_str(&String::from_utf8_lossy(&data));
                    if collected.contains("pty-ready") {
                        break;
                    }
                }
                ChannelMsg::ExtendedData { data, .. } => {
                    collected.push_str(&String::from_utf8_lossy(&data));
                }
                _ => {}
            }
        }
        collected
    })
    .await
    .expect("the shell never produced output");
    assert!(
        output.contains("pty-ready"),
        "unexpected shell output: {output:?}"
    );

    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
    server.get_core_instance().stop().await;
    client.get_core_instance().stop().await;
}

/// Public-key authentication, the method a real client usually prefers.
#[tokio::test]
async fn authorized_key_authenticates_over_the_virtual_address() {
    let (server, client, port, key) = pair_with_public_key_auth().await;

    // A different key must be refused, otherwise the check is not a check.
    let other =
        russh::keys::PrivateKey::random(&mut rand::rngs::OsRng, ssh_key::Algorithm::Ed25519)
            .expect("generate an unrelated key");

    let accepted = authenticate_with_key(&client, port, key).await;
    assert!(accepted, "the authorized key must be accepted");

    let rejected = authenticate_with_key(&client, port, other).await;
    assert!(!rejected, "an unauthorized key must be rejected");

    server.get_core_instance().stop().await;
    client.get_core_instance().stop().await;
}

/// The key pair whose public half is registered as an authorized key.
fn authorized_key_pair() -> russh::keys::PrivateKey {
    russh::keys::PrivateKey::random(&mut rand::rngs::OsRng, ssh_key::Algorithm::Ed25519)
        .expect("generate the authorized key")
}

/// Runs one public-key authentication attempt against the virtual SSH port.
async fn authenticate_with_key(client: &Instance, port: u16, key: russh::keys::PrivateKey) -> bool {
    let stream = client
        .get_core_instance()
        .data_plane_tcp_connect(
            format!("10.126.126.1:{port}").parse().unwrap(),
            Duration::from_secs(10),
        )
        .await
        .expect("connect to the virtual ssh port");
    let mut session = russh::client::connect_stream(
        Arc::new(client::Config::default()),
        stream,
        AcceptAnyHostKey,
    )
    .await
    .expect("ssh handshake");
    let accepted = session
        .authenticate_publickey("root", PrivateKeyWithHashAlg::new(Arc::new(key), None))
        .await
        .expect("public key authentication");
    let success = accepted.success();
    let _ = session
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
    success
}

/// Accepts the server's host key and records what a remote forward delivers.
#[derive(Default)]
struct ForwardRecordingClient {
    forwarded: Arc<std::sync::Mutex<Option<Vec<u8>>>>,
}

impl client::Handler for ForwardRecordingClient {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &ssh_key::PublicKey,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<russh::client::Msg>,
        _connected_address: &str,
        _connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        _session: &mut russh::client::Session,
    ) -> Result<(), Self::Error> {
        let (mut read_half, write_half) = channel.split();
        let forwarded = self.forwarded.clone();
        tokio::spawn(async move {
            // The server keeps the channel open, so read what arrives rather
            // than waiting for an EOF that only comes on disconnect.
            let mut buf = vec![0u8; 64];
            let mut reader = read_half.make_reader();
            if let Ok(read) = reader.read(&mut buf).await {
                buf.truncate(read);
                *forwarded.lock().unwrap() = Some(buf);
            }
            drop(reader);
            let _ = write_half.eof().await;
        });
        Ok(())
    }
}
