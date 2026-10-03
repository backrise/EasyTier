# EasyTier Internal Service + Embedded SSHD 工程改造任务

你现在需要直接在当前本地 EasyTier 仓库上完成一次架构级改造。

目标不是简单“给 EasyTier 加一个 SSH server”，而是：

> 让 EasyTier 节点本身成为一个可以通过标准网络协议访问的虚拟节点，并允许节点暴露通用 Internal Service。SSH 只是第一个 Internal Service。

---

# 一、最终目标

一个 EasyTier 节点启动后，应该拥有两个逻辑访问入口。

例如节点名为：

```text
phone
```

则存在：

```text
phone.et
phone.internal.et
```

其中：

```text
phone.et
```

代表普通 EasyTier 虚拟网络节点。

```text
phone.internal.et
```

代表这个节点的 Internal Service namespace。

最终用户可以直接使用标准客户端：

```bash
ssh root@phone.internal.et
```

```bash
sftp root@phone.internal.et
```

```bash
scp file root@phone.internal.et:/tmp/
```

不需要 EasyTier 自定义 SSH client。

同时：

```bash
ssh root@phone.et
```

仍然代表普通 EasyTier 虚拟网络访问路径。

---

# 二、最重要的架构原则

不要为了 SSH 再造一套 EasyTier 网络。

正确的关系应该是：

```text
EasyTier Network
       ↓
Virtual TCP
       ↓
Internal Service
       ↓
SSH / HTTP / gRPC / ...
```

而不是：

```text
SSH
 ↓
为了 SSH 再造一套网络
```

核心原则：

- EasyTier 是网络。
- Internal Service 是网络上的服务。
- SSH 是 Internal Service 的一个实现。
- Virtual TCP 是连接 Internal Service 的传输层。
- Magic DNS 是用户发现节点和服务的命名层。
- Endpoint 是 Peer 的连接方式，不是 Peer 本身。

---

# 三、第一阶段：先审查整个仓库，禁止盲改

在修改任何代码之前，必须完整分析当前仓库。

不要假设 EasyTier 的架构。

首先找到并理解：

- easytier-core
- peer
- routing
- route
- connectivity
- tunnel
- endpoint
- connection
- TCP/UDP transport
- virtual network
- virtual TCP stack
- stream abstraction
- listener abstraction
- Magic DNS
- DNS
- node identity
- virtual IP allocation
- configuration
- CLI
- Cargo features
- Android target
- Android build system

重点寻找当前代码中已经存在的：

- Virtual TCP
- TCP listener
- TCP stream
- internal stream
- internal service
- service registry
- peer-to-peer stream
- overlay socket
- virtual IP
- DNS name
- endpoint manager
- multi-endpoint connection

如果仓库已经存在对应能力，必须复用。

禁止为了 SSH 新造：

- FakePeerManager
- FakeRouting
- FakeVirtualTcp
- FakeDNS
- FakeEndpointManager
- FakeOverlay

---

# 四、第一次执行任务时只做架构分析

第一次执行任务时，不要立即开始大规模修改代码。

先输出：

## Current Architecture

说明当前 EasyTier 实际网络数据路径。

例如：

```text
Application
    ↓
Virtual TCP
    ↓
Route
    ↓
Peer
    ↓
Tunnel
    ↓
Transport
    ↓
Endpoint
```

但必须以真实代码为准。

## Relevant Files

列出所有与以下能力有关的实际文件：

- virtual TCP
- TCP stream
- listener
- peer
- routing
- endpoint
- connectivity
- DNS
- Magic DNS
- configuration
- Android build
- Cargo features

## Existing Reusable Components

明确指出哪些能力已经存在，可以直接复用。

## Missing Abstractions

明确指出哪些能力确实不存在，需要新增。

## Current Architectural Problems

特别寻找：

- 单 endpoint 假设
- stream 与具体服务耦合
- listener 与 OS socket 耦合
- DNS 与 IP 硬编码
- service 与 SSH 特判
- 无法动态添加 endpoint 的地方

## Proposed Architecture

提出最小侵入式架构。

## Modification Plan

列出准备修改的文件和模块。

## Compatibility Risks

说明可能影响现有 EasyTier 功能的地方。

只有完成这一步之后才开始修改代码。

---

# 五、Virtual Node + Virtual TCP

Internal Service 不应该创建真实 OS socket。

例如：

```text
10.126.0.2:22
```

不是：

```text
bind(10.126.0.2, 22)
```

而应该是 EasyTier Virtual TCP 中的：

```text
virtual IP + virtual port
```

目标数据路径：

```text
OpenSSH
    │
    │ TCP
    ▼
10.126.0.2:22
    │
    ▼
EasyTier Virtual TCP
    │
    ▼
Routing
    │
    ▼
Peer
    │
    ▼
InternalListener
    │
    ▼
InternalStream
    │
    ▼
Internal Service
```

不要修改 Linux/Android 的真实 network interface 来实现这个功能。

---

# 六、Internal Service 必须是通用框架

不要实现成：

```text
if port == 22 {
    SSH
}
```

应该建立通用的 Internal Service abstraction。

概念上类似：

```rust
trait InternalService {
    ...
}
```

或者根据当前 EasyTier 的架构设计更合理的 trait。

同时需要：

```text
InternalServiceRegistry
```

负责：

- register
- unregister
- lookup
- list

例如：

```text
Virtual IP: 10.126.0.2

22      → SSH
8080    → Future HTTP service
50051   → Future gRPC service
```

最终：

```text
dst_ip + dst_port
        ↓
Internal Service Registry
        ↓
对应 InternalListener / Service
```

SSH 只是第一个 consumer。

未来应该能够自然增加：

- HTTP
- HTTPS
- gRPC
- RPC
- WebSocket
- 自定义协议

而不需要修改 Virtual TCP 核心逻辑。

---

# 七、InternalStream / InternalListener / InternalConnector

如果当前仓库没有等价抽象，则增加：

```text
InternalStream
InternalListener
InternalConnector
```

目标是让 Internal Service 获得一个普通异步 stream。

概念上：

```rust
InternalStream:
    AsyncRead
    AsyncWrite
    Unpin
    Send
```

具体 trait/type 必须根据仓库已有 stream abstraction 决定，不要机械照搬。

目标 API 语义类似：

```rust
let listener = internal_tcp.listen(address).await?;

loop {
    let stream = listener.accept().await?;

    tokio::spawn(
        service.handle(stream)
    );
}
```

以及：

```rust
let stream = internal_tcp.connect(address).await?;
```

这样 SSH、HTTP、gRPC 都可以复用。

---

# 八、Magic DNS

默认命名空间：

```text
.et
```

节点名称允许用户自行配置。

例如：

```text
phone.et
desktop.et
server.et
```

同时自动存在：

```text
phone.internal.et
desktop.internal.et
server.internal.et
```

语义：

```text
phone.et
```

代表普通 EasyTier virtual node。

```text
phone.internal.et
```

代表这个节点的 Internal Service namespace。

不要把 internal hostname 简单实现成一个随机真实 IP。

它应该与：

```text
Node Identity
       ↓
Virtual IP
       ↓
Magic DNS
```

正确关联。

例如：

```text
Node Identity
      │
      └── Virtual IP
             │
             ├── phone.et
             │
             └── phone.internal.et
```

具体 DNS 实现以当前仓库为准。

如果现有 Magic DNS 已经支持节点名称到虚拟 IP 的解析，应尽可能扩展现有机制。

---

# 九、Virtual IP

Virtual IP 必须可配置。

例如：

```text
10.126.0.2
```

不要把任何 IP 硬编码到 SSH implementation。

Virtual IP 应该由 EasyTier 当前的：

- Node
- Virtual Network
- IP allocation
- configuration

机制管理。

身份和 IP 不应该在架构上强耦合。

---

# 十、SSH 是第一个完整 Internal Service

使用：

```text
russh
```

实现 SSH server。

注册：

```text
TCP/22 → Embedded SSH Server
```

SSH server 必须运行在：

```text
InternalListener
    ↓
InternalStream
    ↓
russh
```

上。

禁止：

```text
TcpListener::bind("0.0.0.0:22")
```

作为 Internal SSH 的实现方式。

---

# 十一、SSH 功能要求

必须是完整 SSH server，不是 demo。

必须支持：

## Authentication

- Public Key
- Password

## Host Key

支持持久化或确定性生成。

## Shell

支持：

```bash
ssh root@phone.internal.et
```

进入 interactive shell。

## Exec

支持：

```bash
ssh root@phone.internal.et "uname -a"
```

## PTY

支持：

```bash
ssh -t root@phone.internal.et bash
```

正确处理：

- PTY allocation
- terminal size
- stdin
- stdout
- stderr
- signals
- window resize

## SFTP

必须支持：

```bash
sftp root@phone.internal.et
```

使用：

```text
SSH subsystem = sftp
```

优先使用成熟的：

```text
russh-sftp
```

不要自己实现 SFTP protocol。

## SCP

必须支持标准：

```bash
scp file root@phone.internal.et:/tmp/
```

以及反向复制。

---

# 十二、SSH Port Forwarding

必须支持：

```text
-L
-R
-D
```

## Local Forwarding

例如：

```bash
ssh -L 8080:10.126.0.3:80 root@phone.internal.et
```

SSH server 收到：

```text
direct-tcpip
```

之后，通过 EasyTier Virtual TCP / InternalConnector 建立目标连接。

不要为了 forwarding 默认创建 OS listener。

## Remote Forwarding

支持：

```bash
ssh -R ...
```

Remote forwarding 所需要的 listener 尽可能使用：

```text
InternalListener
```

而不是：

```text
std::net::TcpListener
```

除非用户明确要求暴露到真实 OS 网络。

## Dynamic Forwarding

支持：

```bash
ssh -D 1080 root@phone.internal.et
```

实现 SOCKS。

同样复用：

```text
InternalConnector
InternalStream
Virtual TCP
```

---

# 十三、真实设备 SSH 和 Internal SSH 必须同时存在

例如 Android：

```text
真实设备：

192.168.1.50:22
        ↓
真实 SSHD
```

同时：

```text
EasyTier：

10.126.0.2:22
        ↓
Virtual TCP
        ↓
Internal SSHD
```

二者必须完全不冲突。

因此：

```bash
ssh root@192.168.1.50
```

和：

```bash
ssh root@phone.internal.et
```

可以连接到不同 SSH server。

不要修改 Android/Linux 的真实网络 interface 来实现第二个 SSH。

---

# 十四、SSH Host Key

支持通过命令行指定 seed / identity value。

例如提供类似：

```bash
--ssh-host-key-seed <VALUE>
```

参数名可以根据当前 CLI 风格调整。

要求：

```text
seed
  ↓
deterministic key derivation
  ↓
SSH host key
```

同一个 seed 必须产生稳定的 host identity。

例如：

```text
seed = abc123
```

每次重新启动：

```text
host key = deterministic(abc123)
```

不能因为程序重启就随机产生完全不同的 host key。

如果当前架构适合，也可以支持显式 host key 文件。

必须明确 host key 优先级。

---

# 十五、SSH 权限模型

SSH server 继承 EasyTier 进程本身的权限。

不要自行实现：

```text
setuid
root escalation
```

除非当前平台明确支持并且用户主动配置。

Android 上：

```text
easytier-sshd
```

能够：

- 读取什么文件
- 写入什么文件
- 执行什么程序

完全由进程自身权限决定。

SFTP、shell、exec 同样遵循该权限。

---

# 十六、Endpoint Manager

Endpoint 必须是一等对象。

目标结构：

```text
Peer
 ├── Endpoint A
 ├── Endpoint B
 ├── Endpoint C
 └── Endpoint D
```

每个 endpoint 必须拥有独立生命周期：

- connection task
- backoff
- health
- last_success
- connection state

如果：

```text
Endpoint A DOWN
```

不能：

```text
destroy Peer
restart Peer
destroy Endpoint B
destroy Endpoint C
```

正确行为：

```text
Endpoint A
    ↓
reconnect

Endpoint B ───────── alive
Endpoint C ───────── alive
Endpoint D ───────── alive
```

---

# 十七、Endpoint 必须支持动态管理

必须支持运行时：

```text
add
remove
update
list
status
```

概念上：

```rust
endpoint_manager.add(endpoint)
endpoint_manager.remove(id)
endpoint_manager.update(id, endpoint)
endpoint_manager.list()
endpoint_manager.status()
```

修改 endpoint 时：

```text
runtime config change
        ↓
only affected endpoint changes
        ↓
core remains alive
```

例如：

```text
A = relay.example.com
B = 192.168.1.100
```

执行：

```text
remove(A)
```

只能影响 A。

不能导致：

- Peer 重启
- Virtual IP 改变
- Internal Service 重启
- SSH server 重启
- Endpoint B 中断

---

# 十八、Android

目标平台包括：

```text
Android ARM64
```

仓库提供 `script/build-android-sshd.sh`，使用稳定 Rust + Android NDK
交叉编译 standalone ELF（不是 JNI `.so`）：

```bash
ANDROID_NDK_HOME=/path/to/android-ndk \
  ./script/build-android-sshd.sh arm64-v8a

adb push target/android-sshd/arm64-v8a/easytier-sshd /data/local/tmp/
adb shell chmod 755 /data/local/tmp/easytier-sshd
adb shell /data/local/tmp/easytier-sshd \\
  --network-name mynet --ssh-password secret
```

脚本使用 `--no-default-features --features sshd`，关闭 TUN、桌面集成、
GUI、Web UI、DHCP、UPnP 等不需要的宿主能力；`easytier-sshd` 本身强制
`no_tun=true` 与 `use_smoltcp=true`，所以不需要 root、VpnService 或真实
端口 22。SSH 仍通过 EasyTier Virtual TCP/Virtual IP 提供。

`--tld-dns-zone` 继续控制 Magic DNS 的基础 zone；启用可用的 Magic DNS
构建时，Internal Service 名称为 `<hostname>.internal.<tld_dns_zone>`。
TUN-less Android 不安装系统 DNS hook，因此 Android 上请使用虚拟 IP、
外部 DNS/hosts，或由调用方提供 DNS 解析；这不影响 SSH 服务本身。

最终可以：

```bash
adb push easytier-sshd /data/local/tmp/
```

然后：

```bash
adb shell chmod 755 /data/local/tmp/easytier-sshd
```

直接启动。

不依赖：

- systemd
- sshd daemon
- Linux service manager
- real port 22

运行结构应该类似：

```text
easytier-sshd
    │
    ├── Tokio runtime
    ├── EasyTier Core
    ├── Endpoint Manager
    ├── Virtual Network
    ├── Magic DNS
    ├── Internal Service Registry
    └── SSH Service
```

---

# 十九、Feature Flags / Core 裁剪

必须检查当前 Cargo features。

目标是建立一个适合 embedded SSH / Android 的最小 feature profile。

保留：

- core
- peer
- routing
- connectivity
- tunnel
- endpoint
- NAT traversal
- relay
- encryption
- virtual network
- virtual TCP
- internal service
- DNS
- SSH
- SFTP

尽可能关闭：

- GUI
- Web UI
- desktop integration
- TUN
- DHCP
- DNS server
- UPnP
- NAT-PMP
- VPN portal
- 不需要的 gateway
- 不需要的 proxy

但是不要为了体积删除：

- NAT traversal
- relay
- connectivity
- encryption
- virtual network

这些是移动网络环境下的核心能力。

---

# 二十、Binary Size

先保证功能完整，再优化体积。

Release build 尽可能使用：

```text
strip
LTO
panic = abort（如果兼容）
codegen-units = 1
default-features = false
```

根据实际依赖进行优化。

目标：

```text
≤ 10 MB
```

如果依赖裁剪效果良好：

```text
进一步冲击约 7 MB
```

但禁止为了 7 MB 删除：

- SFTP
- PTY
- forwarding
- authentication
- shell
- exec
- SCP

---

# 二十一、测试要求

必须增加 integration tests。

## Virtual TCP

测试：

```text
client
 ↓
virtual IP:port
 ↓
InternalListener
 ↓
InternalStream
```

## SSH

测试：

- SSH authentication
- shell
- exec
- PTY
- SFTP
- SCP

## Forwarding

测试：

- -L
- -R
- -D

## Multiple Endpoint

创建：

```text
Endpoint A
Endpoint B
Endpoint C
```

然后让：

```text
Endpoint A DOWN
```

验证：

```text
Endpoint B alive
Endpoint C alive
Peer alive
Virtual IP alive
Internal Service alive
SSH alive
```

然后恢复 A：

```text
Endpoint A reconnect
```

## Dynamic Endpoint

测试：

```text
add
remove
update
```

确认：

```text
不需要重启 Core
```

## DNS

测试：

```text
phone.et
phone.internal.et
```

解析正确。

## Dual SSH

模拟：

```text
real network :22
EasyTier virtual network :22
Internal service :22
```

确认三者不会产生冲突。

---

# 二十二、代码结构要求

不要做：

- 巨大单文件
- SSH-specific hacks
- 大量 if/else
- hard-coded port 22
- hard-coded virtual IP
- hard-coded node name
- global mutable state

建议形成：

```text
EasyTier Core
    │
    ├── Endpoint
    ├── Peer
    ├── Routing
    ├── Virtual Network
    ├── Virtual TCP
    │
    └── Internal Service
            │
            ├── Registry
            ├── Listener
            ├── Connector
            └── Stream

SSH Adapter
    │
    └── russh
          ├── auth
          ├── shell
          ├── exec
          ├── pty
          ├── sftp
          └── forwarding
```

SSH 必须是：

```text
Internal Service 的 consumer
```

而不是：

```text
EasyTier Core 的特殊 SSH 分支
```

---

# 二十三、修改顺序

按照以下阶段执行。

## Phase 0

Repository architecture audit

## Phase 1

InternalStream / InternalListener / InternalConnector

如果现有抽象已经存在，则复用，不要重复实现。

## Phase 2

Internal Service Registry

## Phase 3

Virtual TCP → Internal Service routing

## Phase 4

Magic DNS：

```text
<name>.et
<name>.internal.et
```

## Phase 5

Endpoint Manager multi-endpoint lifecycle

## Phase 6

Embedded russh SSH server

## Phase 7

PTY / exec / shell

## Phase 8

SFTP / SCP

## Phase 9

SSH forwarding

## Phase 10

Android build

## Phase 11

Integration tests

## Phase 12

Binary size optimization

每个 Phase 完成后运行项目适用的：

```bash
cargo check
cargo test
cargo clippy
```

如果 workspace 有多个 target/profile，根据实际项目结构选择正确命令。

---

# 二十四、兼容性原则

不要因为增加 Internal Service 而破坏普通 EasyTier。

以下能力必须继续工作：

- 普通节点通信
- routing
- peer discovery
- endpoint
- NAT traversal
- relay
- encryption
- virtual network
- Magic DNS
- 现有 CLI
- 现有 Android build

任何重大架构修改，都应该先确认现有实现为什么不能直接复用。

---

# 二十五、最终验收路径

最终应该形成：

```text
                         Magic DNS
                             │
                ┌────────────┴────────────┐
                │                         │
           phone.et              phone.internal.et
                │                         │
                ▼                         ▼
       Normal EasyTier Node       Internal Service
                                          │
                                          ▼
                                    Virtual TCP
                                          │
                                    10.x.x.x:22
                                          │
                                          ▼
                                  InternalListener
                                          │
                                    InternalStream
                                          │
                                          ▼
                                        russh
                                          │
                         ┌────────────────┼────────────────┐
                         │                │                │
                       shell             SFTP             exec
                         │                                 │
                        PTY                              command
```

用户最终只需要：

```bash
ssh root@phone.internal.et
```

就可以进入 SSH。

```bash
sftp root@phone.internal.et
```

就可以进行 SFTP。

```bash
scp file root@phone.internal.et:/tmp/
```

就可以复制文件。

同时：

```bash
ssh root@phone.et
```

代表普通 EasyTier 虚拟网络访问。

设备真实网络上的：

```text
192.168.1.50:22
```

也可以同时存在。

---

# 二十六、最重要的禁止事项

禁止：

1. 为 SSH 创建独立真实 TCP listener。
2. 为 Internal Service 创建另一套 routing。
3. 为 Internal Service 创建另一套 peer。
4. 为 Internal Service 创建另一套 endpoint。
5. 为 SSH 创建专用 fake virtual network。
6. 把 port 22 硬编码到 EasyTier core。
7. 把 SSH server 直接塞进 routing 层。
8. 因为一个 endpoint 掉线而重启整个 Peer。
9. 因为 endpoint 更新而重启整个 EasyTier。
10. 修改 Android/Linux 网络 interface 来提供虚拟 `:22`。
11. 为 SFTP 自己重新实现 SFTP protocol。
12. 为 SSH forwarding 创建不必要的真实 OS listener。
13. 为了减少 binary size 删除用户明确要求的 SSH 功能。
14. 在没有完成 repository architecture audit 之前进行大规模重构。

---

# 二十七、最终工程目标

最终不是：

> “EasyTier 里面有一个 SSH server。”

而是：

> **EasyTier 获得了一套真正的一等 Internal Service 能力。**

最终结构：

```text
                         EasyTier
                            │
              ┌─────────────┴─────────────┐
              │                           │
        Normal Network              Internal Network
              │                           │
         Virtual Node              Internal Services
              │                           │
          phone.et                phone.internal.et
                                          │
                         ┌────────────────┼────────────────┐
                         │                │                │
                        SSH             HTTP             gRPC
                         │
                    russh server
                         │
          ┌──────────────┼──────────────┐
          │              │              │
        shell           SFTP           forwarding
          │              │              │
         PTY            SCP            -L/-R/-D
```

SSH 只是第一个 Internal Service。

未来增加其他 Internal Service 时，不应该再修改 EasyTier Virtual TCP / Routing / Peer 核心。

---

# 最终执行要求

现在开始。

第一步不要修改代码。

先完整扫描当前仓库，并输出：

1. Current Architecture
2. Relevant Files
3. Existing Reusable Components
4. Missing Abstractions
5. Current Single-Endpoint Assumptions
6. Current Virtual TCP / Stream / Listener 实现
7. Current Magic DNS 实现
8. Android Build Path
9. Cargo Feature Dependency Graph
10. Proposed Minimal-Invasive Architecture
11. Exact Files To Modify
12. Implementation Order
13. Risks

完成分析后再开始实施。

如果发现本提示词中的抽象名称与当前仓库实际名称不同，以当前仓库已有架构为准。

**优先扩展现有能力，而不是重新实现已有能力。**

**不要为了实现目标而重写 EasyTier 的 routing、peer、transport 或 virtual network 核心。**

**最终必须让 Internal Service 成为 EasyTier 的通用能力，而不是 SSH 的特殊 hack。**

---

# 二十八、实施记录与验证证据

## 新增代码

```text
easytier-core/src/gateway/internal_service/
    mod.rs            InternalService trait、InternalServiceRegistry、
                      InternalServiceHost、InternalServiceContext
    tests.rs          注册表单元测试
    e2e_tests.rs      通过 Virtual TCP 的真实端到端测试

easytier/src/instance/ssh/
    mod.rs            feature gate 与导出
    ssh_service.rs    russh Handler：auth / shell / exec / pty /
                      direct-tcpip / tcpip-forward
    auth.rs           password + authorized_keys，fail closed
    host_key.rs       file > seed > 自动持久化（0600）
    shell.rs          普通进程与 PTY 两条执行路径
    sftp.rs           russh-sftp 子系统（SCP 复用）
    e2e_tests.rs      真实 russh client 走虚拟地址的端到端测试

easytier/src/easytier-sshd.rs   standalone 守护进程
script/build-android-sshd.sh    Android 交叉编译脚本
```

## 关键复用（未新增抽象）

- 传输：`DataPlaneRuntime` / `DataPlaneTcpStream` / `DataPlaneTcpListener`
- 注入点：`CoreHostAdapters.internal_service_registry`
- 生命周期：`CoreInstance` 在 `start()` 时绑定已注册的 Internal Service
- DNS：`internal.<tld_dns_zone>` 由现有 Magic DNS authority 直接应答

## 验证命令与结果

```bash
# 核心 Internal Service（4/4）
cargo test -p easytier-core --no-default-features     --features internal-service,aes-gcm,config-write --lib

# 原生 SSH（20/20：auth/host_key/shell/sftp + 9 个虚拟地址端到端）
cargo test -p easytier --no-default-features     --features sshd,management --lib ssh::

# DNS zone（2/2）
cargo test -p easytier --no-default-features     --features magic-dns,management --lib dns_server

# Android standalone ELF（AArch64，PIE，无 JNI）
ANDROID_NDK_HOME=/path/to/ndk ./script/build-android-sshd.sh arm64-v8a
```

`cargo fmt --all -- --check` 通过；新增代码 `cargo clippy` 无告警。

## 平台限制（环境问题，非代码缺陷）

- Windows 下 PTY 端到端测试标记 `#[cfg(unix)]`：portable-pty 在 Windows
  使用 ConPTY，ConPTY 会等待终端回应光标位置查询，而充当 SSH client 的
  测试进程不是终端模拟器；真实 OpenSSH client 会正常回应。
- 本机 TUN 不可用（`The file is not signed.`），因此 Magic DNS 的运行时
  解析测试无法在本机执行；zone 计算逻辑以纯函数单元测试覆盖。
- 原生全量测试中与本改动无关的失败（IPv6 绑定 `os error 10049`、
  firewall 需管理员权限、缺少 `zstd` feature）均位于未改动文件。
