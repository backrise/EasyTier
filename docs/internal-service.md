# Internal Service

An **Internal Service** is a service hosted by one EasyTier node and reachable
by other nodes through the overlay, without a host socket. A peer connects to
`<virtual ip>:<port>` inside the virtual network; the data plane's virtual TCP
stack terminates that connection and hands the accepted stream to the service.

SSH is the first Internal Service (`docs/feature-sshd.md`). This document
describes the mechanism itself, so the next service does not have to re-derive
it.

## Where the pieces live

```text
easytier-core/src/gateway/internal_service/   the mechanism (portable core)
    mod.rs        InternalService, InternalServiceRegistry,
                  InternalServiceHost, InternalServiceContext
    tests.rs      registry unit tests
    e2e_tests.rs  two portable nodes over a Ring tunnel

easytier/src/instance/composition.rs          native composition installs a registry
easytier-core/src/instance/mod.rs             CoreHostAdapters.internal_service_registry
easytier-core/src/instance/lifecycle.rs       start()/stop() drive the host
easytier-core/src/instance/management.rs      CoreInstance::register_internal_service

<your service>                                lives outside core, as a consumer
```

The mechanism is portable: it is built on `DataPlaneRuntime` and the socket
factory traits only, so it compiles without operating-system network access.
Core contains no service-specific code and no hard-coded service port.

## Layering rules

Adding a service must not touch routing, peers, transport, or the virtual
network. The chain is fixed:

```text
EasyTier Network -> Virtual TCP -> Internal Service -> <service protocol>
```

- The listener is bound on the node's **own virtual address**, never on a host
  interface.
- A service reaches other overlay nodes through `InternalServiceContext`, not
  through `std::net::TcpStream` / `TcpListener`.
- No fake routing, fake peer manager, or parallel endpoint path is introduced.

## Adding a service

### 1. Implement the trait

`InternalService<H>` is two methods. `H` is the host type parameter of the
instance that will run the service.

```rust
use easytier_core::gateway::internal_service::{InternalService, InternalServiceContext};
use easytier_core::gateway::DataPlaneTcpStream;
use easytier_core::instance::CoreInstanceHost;

struct MyService;

#[async_trait::async_trait]
impl<H> InternalService<H> for MyService
where
    H: CoreInstanceHost,
{
    fn name(&self) -> &str {
        "my-service"
    }

    async fn serve(
        &self,
        stream: DataPlaneTcpStream,
        peer_addr: SocketAddr,
        context: InternalServiceContext<H>,
    ) -> anyhow::Result<()> {
        // Serve the whole connection on `stream`. `context` is how the service
        // reaches other virtual addresses.
        Ok(())
    }
}
```

`serve` is called once per accepted connection, and its future may run
concurrently with other sessions. Returning an error ends that one session
only; it is logged and does not stop the listener.

If your protocol needs a `Tokio AsyncRead + AsyncWrite` stream (as SSH does),
`DataPlaneTcpStream` already is one — pass it straight to your server library.

### 2. Reach other nodes through the context

`InternalServiceContext` is the only supported way to open new overlay
connections, and it is cheap to clone.

```rust
// Dial another virtual address, for example to implement local forwarding.
let stream = context.connect(SocketAddr::new(ip, port)).await?;

// Bind an extra virtual port at runtime, for example to implement a
// remote forward. The caller owns the listener; dropping it releases the port.
let listener = context.bind(0).await?;
```

Both are IPv4-overlay operations. A host name or a real host address is
rejected, because dialing one would silently leave the overlay — exactly the
leak this design exists to prevent.

### 3. Register it and let the host bind it

Register before the instance starts, because the listener set is decided when
the instance starts.

```rust
let service = Arc::new(MyService::new(config));
instance.register_internal_service(port, service.clone())?;
instance.start().await?;
```

`register_internal_service(port, service)` returns an error when:

- the port is already taken by another service in the same instance, or
- the instance was built without a registry (see step 4).

The port is an explicit address other nodes dial. Port `0` asks the data plane
for a free virtual port; read back the address that was actually bound with
`CoreInstance::internal_service_listeners()`.

### 4. Install a registry in the composition root

This is the one piece a native binary must not forget. The registry lives in
the composition root, not in core, so core stays free of service knowledge:

```rust
#[cfg(feature = "internal-service")]
{
    adapters.internal_service_registry = Some(Arc::new(InternalServiceRegistry::new()));
}
```

`easytier/src/instance/composition.rs` does this for every native instance, so
a service that builds an instance through the normal composition path needs
nothing extra. A binary that composes core directly (as `easytier-sshd` does)
must set it too; without it, registration fails with *"this instance has no
internal service registry"*.

## Lifecycle

| Event | What happens |
| --- | --- |
| `CoreInstance::start()` | Each registered service is bound on the virtual address; one accept task per service. A service that fails to bind is logged and the rest stay available. |
| Connection arrives | `serve` is spawned for that connection. |
| Session ends | The per-session future completes; nothing else is affected. |
| `CoreInstance::stop()` | Accept tasks are cancelled and every listener is dropped, releasing its virtual port. |

Stopping the instance cancels every service session through the
`CancellationToken` the host owns. A service that spawns background work must
observe cancellation (SSH cancels its child processes and forward listeners
this way) or that work outlives the listener it belonged to.

## Observing what is bound

```rust
for listener in instance.internal_service_listeners() {
    // requested port, the address actually bound, and the service name
}
```

Useful in logs and tests: the requested port and the bound port differ when the
service asked for port `0`.

## Failures are per service, per session

- A service that cannot bind does not prevent the others from binding.
- An error from `serve` ends that session and is logged at debug level.
- A panic in a session task is confined to that task.

A service should therefore treat a failed `context.connect` as a normal
session error rather than a fatal condition: the handle stays valid after the
host stops, so a dial can legitimately fail.

## Feature flags

| Crate | Feature | Effect |
| --- | --- | --- |
| `easytier-core` | `internal-service` | Enables `proxy-smoltcp-stack`, which is the virtual TCP stack the mechanism binds on. |
| `easytier` | `internal-service` | Mirrors the core feature for native composition. |

A concrete service adds its own feature on top (for SSH, `sshd`). Keep it out
of the default feature set when its dependency tree is large.

## Testing a new service

Follow the existing split: mechanism tests in core, protocol tests next to the
service.

1. **Registry behaviour** — `easytier-core/src/gateway/internal_service/tests.rs`
   covers duplicate ports and removal. Extend it if you add registry semantics.
2. **Transport end to end** — `easytier-core/src/gateway/internal_service/e2e_tests.rs`
   drives two portable instances joined by a Ring tunnel: one binds a service,
   the other dials the virtual address. This is the pattern to copy for a new
   service's plumbing, because it proves the overlay path with no host socket.
3. **Service behaviour** — put it next to the service implementation. For a
   full-stack protocol the strongest test is a real client against the real
   server over a virtual address; see `easytier/src/instance/ssh/e2e_tests.rs`.

Run them with:

```bash
# mechanism
cargo test -p easytier-core --no-default-features \
    --features internal-service,aes-gcm,config-write --lib internal_service

# a concrete service (SSH)
cargo test -p easytier --no-default-features --features sshd,management --lib ssh::
```

## Checklist

- [ ] `InternalService` implemented outside core; core untouched.
- [ ] Listener is on the virtual address; no `std::net` listener anywhere.
- [ ] Every outbound connection goes through `InternalServiceContext`.
- [ ] Port is configuration, not a constant; no hard-coded virtual IP or node
      name.
- [ ] Registered before `start()`.
- [ ] Session work observes the host's cancellation.
- [ ] Registry installed by the composition root of each binary that needs it.
- [ ] Mechanism test and service-level test added.
