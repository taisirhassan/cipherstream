use std::fs;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// A running node, which is stopped when this is dropped
struct TestNode {
    process: Child,
    /// What the node logs. This ends when the node exits.
    log: Receiver<String>,
}

impl Drop for TestNode {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl TestNode {
    /// Start a node and wait until it accepts connections
    fn start(dir: &Path) -> Self {
        let port = TcpListener::bind("0.0.0.0:0")
            .and_then(|listener| listener.local_addr())
            .unwrap()
            .port();

        let mut process = cipherstream(dir)
            .env("RUST_LOG", "info,libp2p_swarm=warn")
            .args(["start", "--port", &port.to_string(), "--data-dir", "."])
            .stdout(Stdio::piped())
            .spawn()
            .expect("Failed to start node");

        let stdout = BufReader::new(process.stdout.take().unwrap());
        let (sender, log) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                println!("[Node {port}]: {line}");
                // Keep reading if the test is over, so that the node never blocks
                let _ = sender.send(line);
            }
        });

        Self { process, log }
    }

    /// Wait until the node logs `text`, and return what follows it on that line
    fn wait_for(&self, text: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            // Fails when the time is up, but also as soon as the node exits
            let line = self
                .log
                .recv_timeout(remaining)
                .unwrap_or_else(|e| panic!("node did not log {text:?}: {e}"));
            if let Some((_, rest)) = line.split_once(text) {
                return rest.trim().to_string();
            }
        }
    }
}

/// The program under test, running in `dir` so that its files end up there
fn cipherstream(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cipherstream"));
    command.current_dir(dir);
    // The caller's settings could name a real database, or change the log
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("CIPHERSTREAM_") {
            command.env_remove(name);
        }
    }
    command
}

// Two separate nodes have to find each other. Sending is only checked as far as
// it is implemented, unless CIPHERSTREAM_STRICT_E2E=1 is set.
#[test]
#[ignore = "starts real nodes, which need multicast to find each other"]
fn test_peer_discovery_and_transfer() {
    // Everything the test creates goes in here, and is removed with it. It is
    // declared before the nodes so that they are stopped first.
    let dir = tempfile::tempdir().unwrap();
    let test_file = "test_file.txt";
    fs::write(
        dir.path().join(test_file),
        "This is a test file for integration testing",
    )
    .unwrap();

    let sender_dir = dir.path().join("sender");
    let receiver_dir = dir.path().join("receiver");
    fs::create_dir(&sender_dir).unwrap();
    fs::create_dir(&receiver_dir).unwrap();

    // The peer ID is logged first, but only a node that is listening has started
    let receiver = TestNode::start(&receiver_dir);
    let receiver_id = receiver.wait_for("Local peer id: ");
    receiver.wait_for("Node started on port");

    let sender = TestNode::start(&sender_dir);
    let sender_id = sender.wait_for("Local peer id: ");
    sender.wait_for("Node started on port");

    sender.wait_for(&format!("Connected to peer: {receiver_id}"));
    receiver.wait_for(&format!("Connected to peer: {sender_id}"));

    let output = cipherstream(dir.path())
        .args(["send", "--file", test_file, "--peer", &receiver_id])
        .output()
        .expect("Failed to send file");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "send failed: {stdout}");
    assert!(
        stdout.contains("File transfer command prepared"),
        "unexpected output of send: {stdout}"
    );

    if std::env::var("CIPHERSTREAM_STRICT_E2E").as_deref() == Ok("1") {
        let received = receiver_dir.join("downloads").join(test_file);
        let deadline = Instant::now() + Duration::from_secs(60);
        while !received.exists() {
            assert!(
                Instant::now() < deadline,
                "file was not received at {}",
                received.display()
            );
            sleep(Duration::from_millis(200));
        }
    }
}
