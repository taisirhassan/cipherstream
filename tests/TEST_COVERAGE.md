# CipherStream tests

Run these commands from the repository root.

```sh
cargo test --locked                       # Default suite, including the README examples
cargo test --locked --test file_transfer_test
cargo test --locked --test integration_test
```

The default suite includes tests that start real nodes. Only the mDNS
test is ignored. It needs multicast so two nodes can discover each other.
It sends a file by peer ID and checks the contents on the receiver.

```sh
cargo test --locked --test integration_test -- --ignored --nocapture
```

## Transfers and commands

[`file_transfer_test.rs`](file_transfer_test.rs) runs nodes in one process
with mDNS and the public DHT disabled. It checks that peers can accept,
refuse, cancel and resume transfers, including after a restart. It also
checks which files peers can find and download, what happens when a file
changes, and whether sharing a download preserves the publisher. One test
starts a download from three peers, stops the publisher and compares the
finished file with the original. Other tests cover incorrect file details
and chunks, and a source that comes back.

The folder tests in the same file check that a copy gets new and changed
files and keeps local edits. They check that a file deleted at the source
stays in the copy and that a file deleted only from the copy comes back.
They also cover two-way sync, restarts, a missing directory that returns
and restrictions on sharing the node's data directory. On Unix they
check recovery after a write failure, a missing drive and a symbolic
link replacing the shared folder.

[`integration_test.rs`](integration_test.rs) starts nodes as separate
processes and runs commands against them. It checks status, connections,
identity across restarts, file offers, trusted senders, the download
directory and transfer listings. It also checks `share`, `shared`,
`search`, `get --share` and `unshare` by path and ID. The folder test
runs `folder share`, `folder sync`, `folder list` and `folder remove`.
It checks that a nested file arrives, that an unknown folder name and a
duplicate sync fail, and that stopping leaves both files in place.
The mDNS test above is in this file.

## Other files in `tests/`

| File | What it checks |
| --- | --- |
| `codec_test.rs` | Round trips for file offers, requests and replies, including folder requests and a 1 MiB chunk. Rejects oversized or incomplete frames and trailing bytes. |
| `crypto_error_handling_test.rs` | Wrong or invalid keys and corrupted, truncated or empty ciphertext. |
| `crypto_signing_test.rs` | Key generation, signing and verification, including empty and large messages and invalid signature lengths. |
| `crypto_performance_test.rs` | Times encryption, decryption, signing, verification and file hashing. Use `-- --nocapture` to see timings. |
| `encryption_integration.rs` | Encrypts a temporary file and checks that decryption restores its contents. |
| `file_hash_test.rs` | Hash consistency, changed contents, empty and large files, and missing paths. |

## Tests in `src/`

Run `cargo test --locked --lib` for the library tests and
`cargo test --locked --bin cipherstream` for the console and interactive
view. `cargo test --locked --doc` compiles the Rust examples in the README.

| Location | What it checks |
| --- | --- |
| `protocol/` | File names and publisher signatures. |
| `file_transfer/files.rs` | File IDs, chunk hashes, partial downloads, cleanup and preserving a different file with the same size and modification time. |
| `file_transfer/folders.rs` | Hidden and recently changed files, invalid paths, detecting local edits and recognizing files copied just before a restart. |
| `file_transfer/folders/store.rs` | Remembering folders across restarts, dates before 1970 and forgetting removed folders. |
| `file_transfer/index.rs` | Searches, changes to shared files and reopening the index after a restart. |
| `file_transfer/fetch.rs` | How requests are split among simulated peers, limits on outstanding requests and recovery from slow, lost or incorrect replies. |
| `file_transfer/service/`, `file_transfer/history.rs` | Retries, cancellation, time to answer offers and which answers and transfer IDs survive a restart. |
| `infrastructure/`, `node.rs` | Configuration, identity, directory locking, network connections, request limits and messaging. |
| `control.rs` | Commands to a running node, the control token, disconnected clients and updates to the interactive view. |
| `console.rs`, `ui/` | Answers to offers, size formatting, folder progress and counts of kept or skipped files, keyboard actions, file paths, transfer speeds and what fits on screen. |
| `core/crypto.rs` | Key generation, encryption, decryption, signatures and file hashing. |
