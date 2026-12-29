# CipherStream - Advanced P2P File Sharing

Cipherstreams is a secure P2P file sharing application built with Rust and **libp2p**, featuring advanced networking protocols, cryptographic security, and comprehensive peer discovery capabilities.

## Project Status

**Work in progress.** You can [send a file to one peer](#send-and-receive-files),
[share files with anyone who connects](#share-and-find-files) or
[keep a copy of a shared folder](#share-and-sync-folders). Downloads can
use several peers at once and resume after an interruption.

Working today:

- mDNS Discovery: Automatic local network peer discovery and connection
- Kademlia DHT: Global peer routing and distributed hash table connectivity
- Gossipsub Messaging: Topic-based publish-subscribe communication
- Request-Response: File offers, searches and requests for missing chunks
- Identify Protocol: Peer identification and capability discovery
- Secure Transport: TCP + Noise encryption + Yamux multiplexing
- File integrity: Both peers verify each chunk with SHA-256

`start` saves the node's private key in `<data-dir>/identity.key`.
Restart with the same directory to keep the same peer ID.

## Key Features

### Advanced Peer-to-Peer Networking
Built on **libp2p** - the same networking stack powering **Ethereum**, **IPFS**, **Filecoin**, and **Optimism**

- **Multi-layer Discovery**: 
- Local Discovery via mDNS (same WiFi/LAN)
- Global Discovery via Kademlia DHT (internet-wide)
- **Ping**: Detect lost connections during transfers
- **Bootstrap Integration**: Automatic connection to IPFS bootstrap nodes for global DHT participation

###  **Enterprise-Grade Security**
- **Secure Transport**: Noise protocol for connection-level encryption
- **Identity Verification**: Cryptographic peer identity validation
- **Library helpers**: AES-256-GCM encryption and Ed25519 signatures are
  available separately. Transfers use Noise without an additional layer
  of file encryption.

### File Transfer

- For files sent with `send`, the receiver decides which offers to accept.
- The sender hashes the file in 1 MiB chunks. It refuses to send a chunk
  if its contents have changed since hashing.
- The receiver verifies each chunk before saving it. On resume, it checks
  the partial file and requests only missing or damaged chunks.
- The receiver rejects names that point outside the download directory.
  For individual downloads, if `a.txt` exists, the new file becomes
  `a (1).txt`, and so on.
- Folder sync copies new and changed files and keeps your local edits.

### Clean Architecture
- Domain-Driven Design: Clear separation between business logic and infrastructure
- Async-First: Built on Tokio for high-performance concurrent operations  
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

### Send and Receive Files

Start a node on each machine. On the sender, replace the example address
with the receiver's peer ID or a reachable address from its `status` output.

```bash
cargo run -- send notes.txt --to /ip4/192.0.2.1/tcp/8000
```

With plain `start`, the receiver's terminal shows the sender, file name,
size and transfer ID. For offer 12, type `y 12` to accept or `n 12` to refuse.
The ID keeps your answer tied to that file if another offer arrives.
You can also run `cargo run -- accept 12` or `cargo run -- refuse 12`
in another terminal on the receiver.

`send` shows progress. Press Ctrl-C in that terminal to cancel. On either node,
run `cargo run -- transfers` to see active and recent transfers. Use
`cargo run -- cancel <ID>` with the ID shown on that node.

Files go to `<data-dir>/downloads` by default. On the receiver, pass
`--download-dir <DIR>` to `start` to change it. Add `--accept-from <PEER_ID>`
once per trusted sender or `--accept-all` to accept files from anyone.
Without a terminal or an [interactive view](#interactive-mode), the node
refuses all other offers.

If the connection drops, the sender retries for about five minutes
without progress. If retries stop or the sender restarts, run the same
`send` command again. If you restart the receiver, use the same data and
download directories and accept the offer again if prompted. The receiver keeps
partial files in `.cipherstream-partial` inside the download directory
and cleans them up after seven days of inactivity.

### Share and Find Files

**Any peer that connects to your node can find and download files you
share without asking you.** To offer a file to just one peer, use
[`send`](#send-and-receive-files).

With the node running, share one or more files from another terminal.

```bash
cargo run -- share notes.txt photo.jpg
cargo run -- shared
```

`share` prints a `get` command with the ID of each file. The files stay
where they are. Each file stays shared until you change, remove or
unshare it, even if you restart the node with the same data directory.

`shared` lists the files you share and marks any that have changed or
been removed. Run `share` again to share a changed file. To stop sharing
a file, use `cargo run -- unshare notes.txt` or give its file ID in
place of the path.

If you share an identical copy at another path, it replaces the earlier
entry in the list without changing either file. Sharing a changed file
again replaces the previous entry for that path.

On another node, run `cargo run -- search` to see what peers share.
To narrow the search, give part of a file name in upper or lower case.

```bash
cargo run -- search notes
cargo run -- search notes --from /ip4/192.0.2.1/tcp/8000
```

`search` asks connected CipherStream peers and peers discovered on the
local network. It does not search the public DHT for files. Each peer
returns up to 256 matches, so try more of the name if a file is missing.

Run `cargo run -- get <ID>` with the file ID from `search` or `share`.
To ask additional peers, add `--from <PEER>` to `search` or `get` once
per peer. Replace the example address with a peer ID or reachable address.
If a peer you name does not answer the initial search, the command fails.

`get` downloads from all peers it finds that share the same contents,
even under different names. It requests chunks from several peers at
once and verifies each chunk before saving it. If a peer disconnects
or sends bad data, `get` asks other peers for the missing chunks.

If all sources disappear, `get` looks for peers and continues when one
becomes available. It gives up after about five minutes without progress.
Run the same command again to reuse the verified chunks in the download
directory. **Pressing Ctrl-C in the `get` terminal cancels the download
and discards the partial file.**

By default, `get` does not share the download. To share the completed
file with anyone who connects, run `cargo run -- get <ID> --share`.
The publisher signs the file ID, name and size. Your node passes on
that signed record, so other peers still see the original publisher's
peer ID.

### Share and Sync Folders

**Any peer that connects to your node and knows the folder's shared
name can download its contents without asking you.** This includes
files you add later.

On the first node, share an existing folder.

```bash
cargo run -- folder share notes --name team
```

Without `--name`, the node uses the folder's own name. The command
prints a `folder sync` command with the peer ID and shared name.

On the other node, give the peer ID or a reachable address, the shared
name and the local folder for the copy. Replace the example address
with one from the first node's `status` output.

```bash
cargo run -- folder sync /ip4/192.0.2.1/tcp/8000 team notes-copy
cargo run -- folder list
```

`folder sync` creates `notes-copy` if needed. Run `folder list` on
either node to see which folders it shares or syncs and check progress.
The copy usually picks up new and changed files within about half a
minute. If a file changed less than two seconds before a scan, the
sharing node waits until the next scan to include it.

- Sync replaces a file only if it still matches a version from the
  shared folder. If you edited it or already had a different file
  there, your file stays. `folder list` shows how many files were kept.
  Move yours out of the way to get the shared version.
- Sync never deletes files from the copy. If the other peer deletes a
  file, you keep it. If you delete a file the peer still shares, your
  node downloads it again.
- To sync both ways, have each node share its local folder and sync
  the other node's folder into that same directory. If both sides edit
  the same file before they sync, each keeps its own version. A file
  deleted on one side comes back from the other.

Sharing and syncing resume after a restart with the same data directory.
Even if the node stops mid-sync, files already copied still get updates.
If the peer goes offline, the node keeps trying, waiting up to a minute
between attempts. If the copy's folder goes missing, for example when
you disconnect a drive, the node waits for it to return before writing
there again.

If all files disappear from a shared folder, `folder list` on the
sharing node reports an error. The node publishes no new list until
files return, then reuses the hashes of unchanged files. If a symbolic
link replaces the folder itself, sharing and syncing pause with an
error until you restore the folder.

To stop sharing or syncing, give `folder remove` the local path, for
example `cargo run -- folder remove notes-copy`. This stops both
sharing and syncing for that path on this node and leaves all files
in place.

Each folder can have up to 100,000 files. The node skips symbolic links
and files or directories whose names start with a dot. It does not
copy permissions, dates or empty directories. You cannot share or sync
the node's data directory or a folder that contains it. Its `shared`,
`folders` and `logs` directories and their subfolders are also excluded.
You can share `downloads`. To sync into it, start the node with
`--download-dir` pointing elsewhere.

### Interactive Mode

Run `cargo run -- ui` in another terminal to watch a running node. To start
a new node with the same view, run `cargo run -- start --interactive`
or `cargo run -- start -i`.

Your peer ID and listening addresses appear at the top. The peer list
shows local peers and connected CipherStream peers. The transfer list
shows the file name, size, progress and status of each active or recent
transfer. Active transfers also show their speed. For `get`, you can see
the publisher and how many peers you are downloading from. In a short
terminal, you see one list at a time.

| Key | Action |
| --- | --- |
| Tab or Left/Right | Switch between peers and transfers |
| Up/Down or `k`/`j` | Select a row |
| Home/End | Select the first or last row |
| Enter | Enlarge the details or return to the lists |
| `p` | Show or hide other peers, including public DHT peers |
| `o` | Connect by peer ID or address |
| `s` | Send a file to the selected peer |
| `a` / `r` | Accept or refuse the selected offer |
| `c` | Cancel the selected transfer after confirmation |
| `q` or Ctrl-C | Quit |

To send a file, select a peer and press `s`. Type or paste the path, or
drop the file into the terminal. Press Enter to send or Esc to go back.

While the view is open, even a node started without a terminal asks about
files it would otherwise refuse. Automatic acceptance still applies. The
top line shows how many offers need an answer.

Quitting `ui` leaves the node and its transfers running. Quitting
`start -i` stops the node. Both ask before quitting if a request from
the view is still pending, such as a connection attempt. `start -i` also
asks if a transfer is unfinished. Press `y` to quit or `n` to stay.
Pressing Ctrl-C a second time also confirms.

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
    // Set `network.local_discovery` to false to disable mDNS.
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

See [Test coverage](tests/TEST_COVERAGE.md) for what each test file checks.

```bash
# Includes tests that start real nodes as separate processes
cargo test

# Run just the ignored mDNS transfer test, which requires multicast
./test.sh integration --no-ignore
```

### Performance Benchmarks

Run `cargo bench` to measure the codec and hashing on your machine.

## Logging & Diagnostics

`start` writes logs to the console and to `<data-dir>/logs`.
With `start --interactive`, logs go only to `<data-dir>/logs`.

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
- Criterion benches: `cargo bench` (see `benches/codec_bench.rs` and `benches/hash_bench.rs`)

## Development Status

### Completed Features

#### Advanced Networking (libp2p)
- **mDNS Local Discovery**: Automatic peer discovery on LAN/WiFi networks
- **Kademlia DHT**: Global peer routing with IPFS bootstrap integration  
- **Gossipsub Messaging**: Topic-based publish-subscribe communication
- **Request-Response**: Direct peer-to-peer file transfer protocol
- Reuse open connections for repeated transfers to the same peer
- **Identify Protocol**: Peer identification and capability advertising
- **Secure Transport**: TCP + Noise encryption + Yamux multiplexing

#### File Transfers
- Send files by peer ID or address and accept or refuse incoming offers
- Index shared files and save their signed metadata and chunk hashes in `<data-dir>/shared`
- Search by name and download the same file from several peers at once
- Share folders and sync new and changed files between nodes
- Track progress and cancel transfers
- Resume interrupted transfers using verified chunks

####  Security & Cryptography
- **AES-256-GCM and Ed25519**: Library helpers for encryption and signatures
- **SHA-256**: Chunk verification on both peers
- **Noise Protocol**: Connection-level encryption and authentication

#### Core Architecture
- **Domain-Driven Design**: Clean separation of concerns
- **Event-Driven Architecture**: Pub/sub domain events
- **Async/Await**: Tokio-based high-performance I/O
- **Configuration Management**: Environment-based configuration
- **Comprehensive Error Handling**: Type-safe error propagation

##  Dependencies & Technology Stack

### **Core Dependencies**

- Networking: `libp2p`
- Async runtime: `tokio`
- Cryptography: `ring`
- Serialization: `serde` with `postcard` for file transfers, the index and transfer history,
  and `serde_json` for commands to the running node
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
- File integrity: SHA-256 verification of each chunk before sending and after receipt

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
