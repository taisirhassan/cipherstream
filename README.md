# CipherStream - Advanced P2P File Sharing

Cipherstreams is a secure P2P file sharing application built with Rust and **libp2p**, featuring advanced networking protocols, cryptographic security, and comprehensive peer discovery capabilities.

## Project Status

**Work in progress: sending and receiving files is not implemented yet.** The `send` command is a placeholder, and nodes refuse incoming file transfer requests.

Working today:

- mDNS Discovery: Automatic local network peer discovery and connection
- Kademlia DHT: Global peer routing and distributed hash table connectivity
- Gossipsub Messaging: Topic-based publish-subscribe communication
- Request-Response: Wire protocol and codec for file transfers (not yet wired to the CLI)
- Identify Protocol: Peer identification and capability discovery
- Secure Transport: TCP + Noise encryption + Yamux multiplexing
- Crypto library: AES-256-GCM, Ed25519 and SHA-256 helpers (not yet applied to transfers)

`start` saves the node's private key in `<data-dir>/identity.key`.
Restart with the same directory to keep the same peer ID.

## Key Features

### Advanced Peer-to-Peer Networking
Built on **libp2p** - the same networking stack powering **Ethereum**, **IPFS**, **Filecoin**, and **Optimism**

- **Multi-layer Discovery**: 
- Local Discovery via mDNS (same WiFi/LAN)
- Global Discovery via Kademlia DHT (internet-wide)
- **Production-grade Protocols**: All 5 core libp2p protocols integrated and operational
- **Bootstrap Integration**: Automatic connection to IPFS bootstrap nodes for global DHT participation

###  **Enterprise-Grade Security**
- **Secure Transport**: Noise protocol for connection-level encryption
- **Identity Verification**: Cryptographic peer identity validation
- **File Encryption**: AES-256-GCM via the `ring` crate, as a library function that transfers do not use yet
- **Digital Signatures**: Ed25519, likewise a library function for now

### Optimized File Transfer
Planned, see [Project Status](#project-status):

- Chunked Transfer: Efficient handling of large files with resumable transfers
- File Integrity: SHA-256 checksums for corruption detection
- Multiple Protocols: Request-response for direct transfers, gossipsub for announcements

### Clean Architecture
- Domain-Driven Design: Clear separation between business logic and infrastructure
- Async-First: Built on Tokio for high-performance concurrent operations  
- Modular Design: Extensible architecture with repository pattern and dependency injection
- Testing: Unit tests plus tests that run real nodes, see [Comprehensive Testing](#comprehensive-testing)

##  Network Architecture

### libp2p Protocol Stack

```text
┌─────────────────────────────────────────────────────┐
│               CipherStream Application              │ 
├─────────────────────────────────────────────────────┤
│  File Transfer Protocol (Custom)                    │
├─────────────────────────────────────────────────────┤
│  mDNS  │  Kademlia  │  Gossipsub  │  Req/Resp │  Protocol Layer
│  Local    │  Global DHT   │  Pub/Sub    │  Direct   │
│  Discovery│  Routing      │  Messaging  │  Transfer │
├─────────────────────────────────────────────────────┤
│              Identify (Peer Discovery)              │
├─────────────────────────────────────────────────────┤
│              Yamux (Stream Multiplexing)            │  Multiplexing
├─────────────────────────────────────────────────────┤
│              Noise (Secure Encryption)              │  Security Layer
├─────────────────────────────────────────────────────┤
│              TCP (Reliable Transport)               │  Transport Layer
├─────────────────────────────────────────────────────┤
│              IP (Internet Protocol)                 │  Network Layer
└─────────────────────────────────────────────────────┘
```

### Example Log Output

```text
Local peer id: 12D3KooWELTKN6YQKcUPRTnjGtsEkAWJhckjiR2HfDEVtLAtyidQ
Added Kademlia bootstrap peer: QmNnooDu7bfjPFoTZYxMNLWUQJyrVwtbZg5gBMjTezGAJN
Added Kademlia bootstrap peer: QmQCU2EcMqAqQPR2i9bChDtGNJchTbq5TbXJJ16u19uLTa
Node started on port 8000
Listening on /ip4/192.0.2.1/tcp/8000
Kademlia bootstrap initiated successfully
mDNS discovered peer: 12D3KooWReuGhuVKjHRD19xP1hTXmJWBwNYPkWXqET2ucoJpzRMA
Connected to peer: 12D3KooWReuGhuVKjHRD19xP1hTXmJWBwNYPkWXqET2ucoJpzRMA
```

## Quick Start

### Prerequisites
- **Rust 1.89+** with Cargo
- Network connectivity for DHT bootstrap (optional for local-only usage)

### Installation & Usage

```bash
# Clone and build
git clone <repository-url>
cd cipherstream  
cargo build --release

# Start a node with mDNS and the public DHT
cargo run -- start --port 8000
```

Leave the node running and use another terminal to query it.

```bash
cargo run -- status       # Show this node's peer ID and listening addresses
cargo run -- peers        # List local peers and connected CipherStream peers
cargo run -- peers --all  # Include other connections, such as public DHT peers
```

To connect, run `cargo run -- connect <peer>`. Replace `<peer>` with the
other node's peer ID or a reachable address from its `status` output.

Every command accepts `--data-dir` (default `~/.cipherstream`). Use the
same directory for `start` and the commands that talk to that node.

### Start Multiple Nodes for Testing

Each running node locks its own data directory. Use `--port 0` to pick a
free port and `--local-only` to disable the public DHT. Nodes can still
discover each other via mDNS and connect directly by address.

```bash
# Terminal 1 - Node A
cargo run -- --data-dir ~/.cipherstream-a start --local-only --port 0

# Terminal 2 - Node B
cargo run -- --data-dir ~/.cipherstream-b start --local-only --port 0

# Terminal 3 - Check whether A has found B
cargo run -- --data-dir ~/.cipherstream-b status
cargo run -- --data-dir ~/.cipherstream-a peers
```

## Advanced Usage Examples

### Basic Network Operations

```rust,no_run
use cipherstream::{AppConfig, DomainResult, InMemoryEventPublisher, LibP2pNetworkService};
use std::sync::Arc;

#[tokio::main]
async fn main() -> DomainResult<()> {
    // Initialize configuration and event system. Clearing
    // `network.bootstrap_peers` turns the DHT off, for local-only use.
    let config = Arc::new(AppConfig::default());
    let event_publisher = Arc::new(InMemoryEventPublisher::new());

    // This constructor creates a temporary identity.
    let network_service = LibP2pNetworkService::new(config, event_publisher).await?;

    // Start listening (automatically enables mDNS + Kademlia bootstrap)
    network_service.start(8000).await?;

    // Subscribe to file announcement topics
    network_service.subscribe_topic("file-announcements").await?;
    network_service.subscribe_topic("peer-discovery").await?;

    tokio::signal::ctrl_c().await?;
    Ok(())
}
```

`publish_message` returns an error if no connected peer has subscribed to
the topic. The node's own subscription does not count.

### Advanced Peer Discovery

```rust,no_run
use cipherstream::{DomainResult, LibP2pNetworkService};

async fn find_peers(network_service: &LibP2pNetworkService) -> DomainResult<()> {
    // Bootstrap custom Kademlia peers
    let custom_bootstrap_peers = vec![
        "/ip4/192.0.2.2/tcp/4001/p2p/QmaCpDMGvV2BGHeYERUEnRQAwe3N8SzbUtfsmvsqQLuvuJ".parse()?,
        "/dnsaddr/bootstrap.libp2p.io/p2p/QmNnooDu7bfjPFoTZYxMNLWUQJyrVwtbZg5gBMjTezGAJN".parse()?,
    ];
    network_service.bootstrap_kademlia(custom_bootstrap_peers).await?;

    // Add a peer to the Kademlia routing table
    let peer = "12D3KooWELTKN6YQKcUPRTnjGtsEkAWJhckjiR2HfDEVtLAtyidQ".parse()?;
    let address = "/ip4/192.0.2.1/tcp/8000".parse()?;
    network_service.add_kademlia_address(peer, address).await?;

    // Find the peers closest to it
    network_service.find_closest_peers(peer).await
}
```

### Cryptographic Operations

```rust,no_run
use cipherstream::{DomainResult, crypto};

async fn protect_file() -> DomainResult<()> {
    // File encryption with AES-256-GCM
    let key = crypto::generate_key()?;
    let file_data = std::fs::read("document.pdf")?;
    let encrypted = crypto::encrypt(&file_data, &key)?;
    assert_eq!(crypto::decrypt(&encrypted, &key)?, file_data);

    // Digital signatures with Ed25519
    let (private_key, public_key) = crypto::generate_signing_keypair()?;
    let signature = crypto::sign_message(&file_data, &private_key)?;
    let is_valid = crypto::verify_signature(&file_data, &signature, &public_key)?;
    println!("Signature valid: {is_valid}");

    // File integrity checking
    let file_hash = crypto::compute_file_hash("document.pdf").await?;
    println!("SHA-256: {file_hash}");
    Ok(())
}
```

## Comprehensive Testing

```bash
# Unit tests, including some that connect nodes within the test process
cargo test

# Also start real nodes as separate processes
./test.sh integration --no-ignore
```

### Performance Benchmarks

Run `cargo bench` to measure the codec and hashing on your machine.

## Development Status
## Logging & Diagnostics

`start` writes logs to the console and to `<data-dir>/logs`.

- Control log verbosity with env or CLI:
  - `CIPHERSTREAM_LOG_LEVEL=debug cargo run -- start --port 8000`
  - `cargo run -- --quiet start` (forces warn-level)
- Enable JSON logs for production by setting:
  - `CIPHERSTREAM_LOG_FORMAT=json` (see below)

### JSON log output

Set `CIPHERSTREAM_LOG_FORMAT=json` to switch the console layer to JSON (useful for log aggregation).
Set `CIPHERSTREAM_LOG_FILE_FORMAT=json` to emit JSON logs to file.
Set `CIPHERSTREAM_LOG_ROLL=hourly|daily` to control file rotation (default: daily).

### Profiling & Benchmarks

- Install flamegraph: `cargo install flamegraph`
- Run flamegraph: `cargo flamegraph -- cargo run -- start --port 8000`
- Criterion benches: `cargo bench` (see `benches/codec_bench.rs`)
  - Added benches: `hash_bench.rs`, `request_response_bench.rs`

## Persistence Backend

- Default backend: in-memory repositories.
- Enable sled durable backend by setting:
  - `CIPHERSTREAM_REPO_BACKEND=sled`
  - Optional path: `CIPHERSTREAM_DB_PATH=".cipherstream_db"` (default value)
- Startup fails if the database cannot be opened, for example because another node is using it.

### Completed Features

#### Advanced Networking (libp2p)
- **mDNS Local Discovery**: Automatic peer discovery on LAN/WiFi networks
- **Kademlia DHT**: Global peer routing with IPFS bootstrap integration  
- **Gossipsub Messaging**: Topic-based publish-subscribe communication
- **Request-Response**: Direct peer-to-peer file transfer protocol
- **Identify Protocol**: Peer identification and capability advertising
- **Secure Transport**: TCP + Noise encryption + Yamux multiplexing

####  Security & Cryptography
- **AES-256-GCM**: Hardware-accelerated file encryption  
- **Ed25519**: Digital signatures for integrity and authenticity
- **SHA-256**: File hashing for corruption detection
- **Noise Protocol**: Connection-level encryption and authentication

#### Core Architecture
- **Domain-Driven Design**: Clean separation of concerns
- **Repository Pattern**: Data persistence abstraction
- **Event-Driven Architecture**: Pub/sub domain events
- **Async/Await**: Tokio-based high-performance I/O
- **Configuration Management**: Environment-based configuration
- **Comprehensive Error Handling**: Type-safe error propagation

### Next Development Phase

#### File Transfer Implementation
- **SendFile Use Case**: Complete peer-to-peer file transfer workflow
- **ReceiveFile Use Case**: File reception with progress tracking  
- **Transfer Progress**: Real-time progress updates and resumption capability

#### ** Enhanced User Interface** 
- **CLI Improvements**: Rich peer management and transfer commands
- **Interactive Mode**: Real-time network status and peer monitoring

###  **Future Enhancements**

#### Performance Optimizations
- **Connection Pooling**: Persistent peer connections for repeated transfers
- **Multi-peer Distribution**: Swarming downloads from multiple sources
- **Advanced Features**: File indexing, metadata storage, directory sync

##  Dependencies & Technology Stack

### **Core Dependencies**

- Networking: `libp2p`
- Async runtime: `tokio`
- Cryptography: `ring`
- Serialization: `serde` with `postcard` (wire protocol) and `serde_json` (storage)
- Storage: `sled` (optional backend)
- CLI: `clap`
- Logging: `tracing`

See [Cargo.toml](Cargo.toml) for versions and features.

## Why CipherStream?

### Production-Grade libp2p Implementation

CipherStream leverages **libp2p** - the same networking foundation trusted by:
- Ethereum: Blockchain peer-to-peer networking
- IPFS: Distributed file system protocol  
- Filecoin: Decentralized storage network
- Optimism: Layer 2 scaling solution

### **Advanced Peer Discovery Capabilities**

- Local Networks: Zero-config discovery via mDNS on WiFi/LAN
- Global Networks: Internet-wide peer routing via Kademlia DHT  
- For a peer ID, `connect` uses a known mDNS address or, if none is known,
  queries the DHT when enabled. A failed local dial does not trigger a DHT lookup.
- Real-time Updates: Dynamic peer join/leave detection

### **Enterprise Security Standards**

- Transport Security: Noise protocol for connection-level protection
- Identity Verification: Cryptographic peer authentication
- Planned for file transfers: AES-256-GCM encryption and Ed25519 signatures, both already available as library functions

##  Contributing

1. **Fork** the repository
2. **Create** a feature branch: `git checkout -b feature/amazing-feature`
3. **Implement** changes with comprehensive tests
4. **Ensure** all tests pass: `cargo test`
5. **Submit** a Pull Request with detailed description

### **Development Guidelines**

- **Code Quality**: All code must pass `cargo clippy` and `cargo fmt`
- **Test Coverage**: New features require corresponding tests
- **Documentation**: Public APIs must be documented
- **Performance**: Benchmark critical paths for regression detection

##  License

This project is licensed under the [MIT License](LICENSE).

---

*Built with Rust and libp2p.*
