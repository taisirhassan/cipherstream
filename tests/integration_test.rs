use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread::sleep;
use std::time::{Duration, Instant};

const START: [&str; 4] = ["start", "--local-only", "--port", "0"];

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
        let mut process = cipherstream(dir)
            .env("RUST_LOG", "info,libp2p_swarm=warn")
            .args(START)
            .stdout(Stdio::piped())
            .spawn()
            .expect("Failed to start node");

        let stdout = BufReader::new(process.stdout.take().unwrap());
        let id = process.id();
        let (sender, log) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                println!("[Node {id}]: {line}");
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

/// The program under test, keeping its files in `dir`
fn cipherstream(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cipherstream"));
    command.current_dir(dir).args(["--data-dir", "."]);
    // The caller's settings could name a real database, or change the log
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("CIPHERSTREAM_") {
            command.env_remove(name);
        }
    }
    command
}

/// Run a command to its end, returning its output, or its error if it fails
fn run(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut process = cipherstream(dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Not a single command prints enough to fill up the pipes
    let deadline = Instant::now() + Duration::from_secs(60);
    while process.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            process.kill().unwrap();
            process.wait().unwrap();
            panic!("{args:?} does not end");
        }
        sleep(Duration::from_millis(10));
    }
    let output = process.wait_with_output().unwrap();
    if output.status.success() {
        Ok(String::from_utf8(output.stdout).unwrap())
    } else {
        Err(String::from_utf8(output.stderr).unwrap())
    }
}

#[test]
fn commands_use_the_running_node() {
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (first, second) = (first.path(), second.path());
    let error = run(first, &["peers"]).unwrap_err();
    assert!(error.contains("No node is running"), "{error}");

    let node = TestNode::start(first);
    let id = node.wait_for("Local peer id: ");
    node.wait_for("Node started on port");
    let other = TestNode::start(second);
    let other_id = other.wait_for("Local peer id: ");
    other.wait_for("Node started on port");

    let error = run(first, &START).unwrap_err();
    assert!(error.contains("already running"), "{error}");

    // Addresses become known shortly after the node has started
    let deadline = Instant::now() + Duration::from_secs(30);
    let address = loop {
        let status = run(second, &["status"]).unwrap();
        assert!(status.contains(&other_id), "{status}");
        if let Some((_, addresses)) = status.split_once("Address: ") {
            break addresses.lines().next().unwrap().to_string();
        }
        assert!(Instant::now() < deadline, "no address");
        sleep(Duration::from_millis(50));
    };
    let connected = run(first, &["connect", &address]).unwrap();
    assert_eq!(connected.trim(), format!("Connected to {other_id}"));
    // The other end can take a moment longer to consider the connection open. Its
    // log does not help, as the nodes may have found each other before this.
    let connected = |peers: &str| {
        let mut lines = peers.lines();
        lines.any(|line| line.starts_with(&id) && line.contains(" connected "))
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let peers = run(second, &["peers", "--all"]).unwrap();
        if connected(&peers) {
            break;
        }
        assert!(Instant::now() < deadline, "not connected: {peers}");
        sleep(Duration::from_millis(50));
    }

    // Restarting does not change who we are
    drop(node);
    let node = TestNode::start(first);
    assert_eq!(node.wait_for("Local peer id: "), id);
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
