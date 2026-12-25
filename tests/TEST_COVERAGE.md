# CipherStream tests

Run these commands from the repository root.

```sh
cargo test --all --locked                           # Default suite and README examples
cargo test --locked --test codec_limits_test        # One test file
cargo test --locked --test integration_test -- --ignored --nocapture
```

The last command starts two nodes and requires multicast for mDNS. It checks
that each node connects to the other and that the CLI prepares a `send`
command. Setting `CIPHERSTREAM_STRICT_E2E=1` also checks for a downloaded
file. That check is expected to fail until file delivery is implemented.

## Test files

| File | What it checks |
| --- | --- |
| `codec_test.rs` | Protocol name and framed handshake and chunk round trips, including a 1 MiB chunk. |
| `codec_limits_test.rs` | Rejection of excessive lengths, trailing bytes, oversized control messages and invalid outgoing frames. |
| `protocol_message_test.rs` | Postcard round trips for handshake, chunk, cancellation and completion messages. |
| `crypto_error_handling_test.rs` | Wrong or invalid keys and corrupted, truncated or empty ciphertext. |
| `crypto_signing_test.rs` | Key generation, signing and verification, including empty and large messages and invalid signature lengths. |
| `crypto_performance_test.rs` | Times encryption, decryption, signing, verification and file hashing. Use `-- --nocapture` to see timings. |
| `encryption_integration.rs` | Encrypts a temporary file and checks that decryption restores its contents. |
| `file_hash_test.rs` | Hash consistency, changed contents, empty and large files, and missing paths. |
| `file_metadata_test.rs` | JSON fields and round trips with special characters, empty fields and the maximum file size representable by `u64`. |
| `file_transfer_test.rs` | Application setup with in-memory repositories and a local encryption round trip. |
| `sled_backend_test.rs` | File, transfer and peer persistence across reopen, concurrent transfer updates and database open errors. |
| `integration_test.rs` | Two-node connectivity and CLI preparation as described above. Ignored by default. |
