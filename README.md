# CipherStream

CipherStream is a peer-to-peer file sharing tool built with Rust and libp2p.
Send a file to one peer, download from several at once, or sync a folder.
Use the command line or the interactive terminal view.

<img src="docs/media/send.gif" width="820" alt="Bob accepts holiday.mp4 from Alice in the interactive view and watches the transfer finish.">

All recordings use nodes on one computer.

## Install

Use Rust 1.89+ and Cargo. Add Cargo's bin directory (usually `~/.cargo/bin`)
to your `PATH`.

```sh
git clone https://github.com/taisirhassan/cipherstream.git
cd cipherstream
cargo install --path . --locked
cipherstream --help
```

## Quick start

Open three terminals in the clone. Keep the first two running.

**1. Start Bob's node** in interactive mode on port 8000 (the default).

```sh
cipherstream --data-dir ~/.cipherstream-bob start --local-only -i
```

**2. Start Alice's node** on a free port.

```sh
cipherstream --data-dir ~/.cipherstream-alice start --local-only --port 0
```

**3. Send this README** to Bob on the same computer.

```sh
cipherstream --data-dir ~/.cipherstream-alice send README.md --to /ip4/127.0.0.1/tcp/8000
```

In Bob's terminal, press **Tab** for Transfers, then **a** to accept.
Alice sees `Sent README.md`. Bob gets `~/.cipherstream-bob/downloads/README.md`.
Press **q** to stop Bob and **Ctrl-C** to stop Alice.

Each node locks its own `--data-dir`. Reuse that directory for every
command. Restarts preserve the peer ID, shares and sync settings.
Keep `identity.key` private.

## Send to another computer

These examples use the default data directory, `~/.cipherstream`.
Run `cipherstream start --local-only` on both computers. This disables
the public DHT and UPnP. LAN discovery and direct connections still work.

Find Bob with `cipherstream peers` in another terminal. Replace `PEER`
with his peer ID or a reachable address from his `cipherstream status`.

```sh
cipherstream send notes.txt --to PEER
```

Bob sees the sender, filename, size and transfer ID. For offer 12,
type `y 12` to accept or `n 12` to refuse. From another terminal, run
`cipherstream accept 12` or `cipherstream refuse 12`.

- To accept automatically, add `--accept-from PEER_ID` to `start` once
  per trusted sender, or `--accept-all` for anyone. Without a terminal
  or attached view, the node refuses other offers.
- `--download-dir DIR` overrides `<data-dir>/downloads`. Individual downloads
  reject paths outside it and never overwrite files. A second `notes.txt`
  becomes `notes (1).txt`.
- `cipherstream transfers` lists active and recent transfers. Use the local
  ID with `cipherstream cancel ID`, or press **Ctrl-C** during `send`.

## Connect over the internet

`cipherstream start` listens on TCP and QUIC (UDP) on port 8000 by default.
It asks the router to forward ports using UPnP and uses the public DHT
to find peers by ID. `--local-only` turns off both. You can still use
a relay.

If neither router lets the other peer in, run a relay on a server both
can reach, or on a home computer with port forwarding. Open port 8000
for both TCP and UDP. Get Alice's and Bob's peer IDs from
`cipherstream status` on each computer.

```sh
cipherstream relay --allow ALICE_ID --allow BOB_ID
```

Both peers need permission to use the relay. This gives them no access
to shared files. **Using `--public` instead lets anyone use your bandwidth.**
If a node runs on the same computer, give the relay its own `--data-dir`
and use a different `--port` for the node.

The relay prints `Relay address: ...` for its network interfaces.
Behind a router or in many clouds, replace the private address with
the public IP address or use `/dns/relay.example.org` in place of
`/ip4/IP`. Keep the relay's peer ID at the end.

Start both nodes with one address for the relay. Try QUIC first.

```sh
cipherstream start --local-only --relay /ip4/IP/udp/8000/quic-v1/p2p/RELAY_ID
```

If UDP is blocked, use `/ip4/IP/tcp/8000/p2p/RELAY_ID` instead.
Once Bob's node has registered with the relay, Alice needs only Bob's ID.

```sh
cipherstream send notes.txt --to BOB_ID
```

The nodes try to switch to a direct connection. While they still use
the relay, `cipherstream peers` shows `via relay`. If Alice didn't start
with `--relay`, she can use the full address containing `/p2p-circuit`
from Bob's `cipherstream status` instead of his ID. The relay must still
allow her.

All tests run on one computer. We haven't tested real home routers.

## Share and download files

**Choose who can download without asking.** For `share`, `folder share`
and `get --share`, use `--allow PEER_ID` once per peer or `--public` for
everyone who connects. Find Bob's ID in `cipherstream peers` or ask him
to run `cipherstream status`.

Peers without access can't find the file or tell from your node's
replies that you share it. Sharing it again replaces the previous choice.
Anyone who already has a copy can keep it and share it with others.

```sh
# Alice
cipherstream share notes.txt photo.jpg --allow BOB_ID
cipherstream shared

# Bob
cipherstream search notes
cipherstream get FILE_ID
```

Use the ID from `search` or the `get` command printed by `share`.
Bob's node downloads chunks in parallel from peers with identical files,
even under different names. It switches sources if a peer disconnects
or sends bad data.

<img src="docs/media/get.gif" width="820" alt="Bob searches by name and downloads a file from two peers who share it with him.">

- `search` asks connected CipherStream peers and locally discovered peers.
  Filter by part of a name, ignoring case. Limits are 256 matches per
  peer and 10,000 overall.
- Files shared only through a folder don't appear in `search`. Use
  `folder sync` with the shared folder name to get them.
- Repeat `--from PEER` on `search` or `get` to include more peers.
  Each must answer the initial search or the command fails.
- By default, `get` doesn't add downloads to your shared files.
  `cipherstream get FILE_ID --share --allow CAROL_ID` shares the file
  with Carol and keeps the original publisher's signature.
  **If you share your download directory or a folder containing it,
  peers with access to that folder can also get files you receive
  through `get` or `send`.**
- `share` leaves files in place. Matching paths or contents replace the
  previous entry. Changed or missing files become unavailable and
  `shared` flags them. After edits, rerun `share`. To stop sharing,
  run `cipherstream unshare notes.txt` or use the file ID.

**Restart limitation.** After a restart, individually shared files and
shared folders can retain old hashes if a replacement has exactly the
same size and modification time. Mismatched chunks are refused. Rerun
`share` for an individual file, or update the file's modification time
to trigger a folder rescan.

### Resume a transfer

After a disconnect, `send` retries and `get` looks for sources until
about five minutes pass without progress. If only the receiver restarts,
reuse its data and download directories and accept again if prompted. If
the sender restarts or retries end, repeat `send`. Repeat an interrupted
`get` to resume it.

The receiver rechecks `.cipherstream-partial` in the download directory,
requests only missing or damaged chunks and removes partial files after
seven days of inactivity. **Ctrl-C during `get` discards the partial file.**

## Share and sync folders

**Allowed peers who know the shared name can copy current and future
files without asking.** Omit `--name` to use the folder name. Share the
folder again under the same name to change who can sync it. Removing
access stops updates and leaves existing copies in place.

```sh
# Alice shares an existing folder
cipherstream folder share notes --name team --allow BOB_ID

# Bob uses Alice's peer ID or address
cipherstream folder sync PEER team notes-copy
cipherstream folder list
```

`folder share` prints the sync command. Sync creates `notes-copy` if needed.
Updates usually arrive within 30 seconds. Files modified in the last two
seconds wait another scan. Pauses here are shortened.

<img src="docs/media/folder.gif" width="820" alt="Alice shares a folder with Bob using --allow. Her next edit appears in his copy.">

- **Edits.** Sync replaces only unchanged copies. Local edits and different
  existing files stay. Move yours aside for the shared version. Avoid
  editing a file while sync is replacing it.
- **Deletions.** Sync never deletes local files. Deleting the original
  leaves the copy intact. Deleting only the copy triggers another download.
- **Two-way sync.** Each peer shares its folder and syncs the other's into
  it. If both edit the same file before syncing, each keeps its own
  version. A file deleted on only one side returns from the other.

`folder list` reports progress, errors and kept or skipped files.
`cipherstream folder remove notes-copy` stops sharing and syncing that
local path without deleting anything.

<details>
<summary>Folder limits and recovery</summary>

- Limits are 1 TiB per file, 100,000 files per folder, 64 MiB per
  listing, 1,024 bytes per relative path and 240 bytes per name.
- Sync skips symlinks, dot-prefixed names, empty directories, timestamps
  and permissions.
- Excluded paths include the data directory, its ancestors and its
  `shared`, `folders` and `logs` trees. You can share `downloads`.
  To sync into it, point `--download-dir` elsewhere.
- Sync resumes after restarts, even mid-copy. It waits for missing
  destinations and retries offline peers at intervals up to a minute.
  A symlink replacing either root pauses sync until restored.
- If all files disappear, `folder list` reports an error. The node
  resumes publishing when files return, reusing unchanged hashes.

</details>

## Interactive view

`cipherstream ui` attaches to a node and leaves transfers running on exit.
Quitting `cipherstream start -i` (`--interactive`) stops the node.
Both show offers, progress and speed. `get` also shows the publisher
and peer count.

<details>
<summary>Keyboard shortcuts</summary>

- **Tab** or **Left/Right** switches lists. Short terminals show one list.
- **Up/Down** or **k/j** selects a row. **Home/End** jumps to either end.
  **Enter** toggles enlarged details.
- **p** toggles other peers. **o** connects by ID or address.
- **s** sends to the selected peer. Type, paste or drop a path, then
  press **Enter**. **Esc** backs out.
- **a** accepts, **r** refuses and **c** asks to cancel.
- **q** or **Ctrl-C** quits. Pending requests prompt for confirmation,
  as do unfinished transfers with `start -i`. Confirm with **y** or
  Ctrl-C again. Press **n** to stay.

</details>

## How it works

```mermaid
flowchart LR
    C[Command line] --> N[Local node]
    U[Terminal view] --> N
    N <--> F[Files and state]
    N <--> L[libp2p] <--> P[Other peers]
```

mDNS discovers LAN peers. By default, nodes also join the public Kademlia
DHT via IPFS bootstrap peers. File searches go directly to peers.
`peers --all` includes DHT connections. Identify reports peer capabilities.
Ping detects lost connections.

`cipherstream connect PEER` reuses an existing connection. For a peer ID,
it tries known local addresses, then configured relays, then the DHT
if enabled. If one fails, it tries the next. For an explicit address,
it tries only that address. Nodes use TCP for peers discovered by mDNS
because it was faster in local tests.

### Download verification

Bob checks the size and ordered list of SHA-256 chunk hashes against
the file ID. Sources verify each 1 MiB chunk before sending. Bob verifies
it again before writing.

```mermaid
flowchart LR
    A[Alice] -->|Chunks 1 and 3| H{Hash matches?}
    C[Carol] -->|Chunks 2 and 4| H
    H -->|Yes| W[Write chunk]
    H -->|No| R[Ask another peer]
```

### Security

TCP uses Noise and QUIC uses TLS 1.3. Both encrypt traffic and authenticate
peer IDs. A relay can see who connects to whom and how much data passes
between them, but it can't read the contents.

**UPnP is on by default.** If your router grants the request, peers can
connect from the internet. Use `start --local-only` to skip the request
and stay off the public DHT.

Peers can see your address. CipherStream doesn't encrypt files on disk.
Publishers sign the IDs, names and sizes of individually shared files.
Folder listings have no publisher signature. A valid signature doesn't
guarantee safe contents. Only `send` asks permission by default.

CipherStream is under development and hasn't had an external audit.

<details>
<summary>Logging</summary>

`start` logs to `<data-dir>/logs` and, unless interactive, the console.

- `CIPHERSTREAM_LOG_LEVEL=debug` overrides `RUST_LOG`. `--quiet` overrides
  both, limiting console and file logs to warnings and errors.
- `CIPHERSTREAM_LOG_FORMAT=json` selects console JSON.
  `CIPHERSTREAM_LOG_FILE_FORMAT=json` does the same for files.
- `CIPHERSTREAM_LOG_ROLL` accepts `hourly` or `daily` (default).

</details>

## Development

Each layer uses only the ones above it in this list.

- [Core](src/core/) defines `Access`, cryptographic helpers and the common
  error type.
- [Protocol](src/protocol/) defines the messages exchanged by nodes, how
  they are encoded and the limits on their size and number.
- [Infrastructure](src/infrastructure/) manages libp2p connections,
  configuration and the node's data directory. It also runs the relay.
- [File transfers](src/file_transfer/) handle offers, sharing, search,
  downloads from several peers and folder sync.
- [Node](src/node.rs) starts the network and transfers.
  [Control](src/control.rs) lets local clients talk to the running node
  through JSON commands.
- The binary [parses commands](src/cli.rs), [runs them](src/main.rs)
  and shows results in the [console](src/console.rs) or the
  [interactive view](src/ui/).

See [test coverage](tests/TEST_COVERAGE.md) and [benchmarks](benches/).

```sh
cargo test --locked         # Includes real nodes
cargo test --locked --doc   # README examples
cargo bench --locked        # Codec and hashing
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
# mDNS requires multicast
cargo test --locked --test integration_test -- --ignored
```

<details>
<summary>Rust examples</summary>

Start with a temporary identity and both Kademlia and UPnP disabled. Set
`config.network.local_discovery = false` to disable mDNS. Gossipsub
publishing requires another connected subscriber.

```rust,no_run
use cipherstream::{AppConfig, DomainResult, LibP2pNetworkService};
use std::sync::Arc;

#[tokio::main]
async fn main() -> DomainResult<()> {
    let mut config = AppConfig::default();
    config.network.stay_local();
    let network = LibP2pNetworkService::new(Arc::new(config)).await?;
    network.start(0).await?;
    network.subscribe_topic("updates").await?;
    tokio::signal::ctrl_c().await?;
    Ok(())
}
```

With Kademlia enabled, add a peer and start a lookup.

```rust,no_run
use cipherstream::{DomainResult, LibP2pNetworkService};

async fn lookup(net: &LibP2pNetworkService, id: &str, address: &str) -> DomainResult<()> {
    let peer = id.parse()?;
    net.add_kademlia_address(peer, address.parse()?).await?;
    net.find_closest_peers(peer).await
}
```

Use the separate AES-256-GCM and Ed25519 helpers.

```rust
use cipherstream::{crypto, DomainResult};

fn main() -> DomainResult<()> {
    let data = b"notes";
    let key = crypto::generate_key()?;
    let encrypted = crypto::encrypt(data, &key)?;
    assert_eq!(crypto::decrypt(&encrypted, &key)?, data);
    let (secret, public) = crypto::generate_signing_keypair()?;
    let signature = crypto::sign_message(data, &secret)?;
    assert!(crypto::verify_signature(data, &signature, &public)?);
    Ok(())
}
```

</details>

## License

[MIT](LICENSE)
