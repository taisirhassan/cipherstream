use libp2p::PeerId;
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
    fn start(dir: &Path, options: &[&str]) -> Self {
        Self::run(dir, &[&START, options].concat())
    }

    fn run(dir: &Path, args: &[&str]) -> Self {
        let mut process = cipherstream(dir)
            .env("RUST_LOG", "info,libp2p_swarm=warn")
            .args(args)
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
    // Otherwise nodes ask questions in the terminal that the tests are run in
    command.stdin(Stdio::null());
    // The caller's settings could change the log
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

/// An address of the node that is running in `dir`
fn address_of(dir: &Path) -> String {
    // Addresses become known shortly after the node has started
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let status = run(dir, &["status"]).unwrap();
        if let Some((_, addresses)) = status.split_once("Address: ") {
            return addresses.lines().next().unwrap().to_string();
        }
        assert!(Instant::now() < deadline, "no address");
        sleep(Duration::from_millis(50));
    }
}

/// Wait until the node that is running in `dir` is connected to a peer. Its log
/// does not help, as nodes can find each other before they have started.
fn wait_until_connected(dir: &Path, peer: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let peers = run(dir, &["peers", "--all"]).unwrap();
        let mut lines = peers.lines();
        if lines.any(|line| line.starts_with(peer) && line.contains(" connected ")) {
            return;
        }
        assert!(Instant::now() < deadline, "not connected: {peers}");
        sleep(Duration::from_millis(50));
    }
}

#[test]
fn commands_use_the_running_node() {
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (first, second) = (first.path(), second.path());
    let error = run(first, &["peers"]).unwrap_err();
    assert!(error.contains("No node is running"), "{error}");

    let node = TestNode::start(first, &[]);
    let id = node.wait_for("Local peer id: ");
    node.wait_for("Node started");
    let other = TestNode::start(second, &[]);
    let other_id = other.wait_for("Local peer id: ");
    other.wait_for("Node started");

    let error = run(first, &START).unwrap_err();
    assert!(error.contains("already running"), "{error}");
    let error = run(first, &["ui"]).unwrap_err();
    assert!(error.contains("needs a terminal"), "{error}");

    let status = run(second, &["status"]).unwrap();
    assert!(status.contains(&other_id), "{status}");
    let connected = run(first, &["connect", &address_of(second)]).unwrap();
    assert_eq!(connected.trim(), format!("Connected to {other_id}"));
    // The other end can take a moment longer to consider the connection open
    wait_until_connected(second, &id);

    // There is no terminal to ask in
    fs::write(second.join("a.txt"), "hello").unwrap();
    let error = run(second, &["send", "a.txt", "--to", &address_of(first)]).unwrap_err();
    assert!(error.contains("does not accept files"), "{error}");
    let error = run(second, &["send", "b.txt", "--to", &address_of(first)]).unwrap_err();
    assert!(error.contains("b.txt"), "{error}");
    let error = run(second, &["cancel", "1"]).unwrap_err();
    assert!(error.contains("already ended"), "{error}");

    // Restarting does not change who we are
    drop(node);
    let trust = ["--accept-from", &other_id, "--download-dir", "received"];
    let node = TestNode::start(first, &trust);
    assert_eq!(node.wait_for("Local peer id: "), id);
    node.wait_for("Node started");

    let sent = run(second, &["send", "a.txt", "--to", &address_of(first)]).unwrap();
    assert_eq!(sent.trim(), format!("Sent a.txt (5 B) to {id}"));
    let received = Path::new("received").join("a.txt");
    assert_eq!(fs::read_to_string(first.join(&received)).unwrap(), "hello");
    let transfers = run(first, &["transfers"]).unwrap();
    assert!(transfers.contains(&other_id), "{transfers}");
    let received = received.display().to_string();
    assert!(transfers.contains(&received), "{transfers}");
    let transfers = run(second, &["transfers"]).unwrap();
    assert!(transfers.contains("refused: the receiver"), "{transfers}");
}

#[test]
fn files_can_be_shared_and_got() {
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (first, second) = (first.path(), second.path());
    let node = TestNode::start(first, &[]);
    let id = node.wait_for("Local peer id: ");
    node.wait_for("Node started");
    let other = TestNode::start(second, &[]);
    let other_id = other.wait_for("Local peer id: ");
    other.wait_for("Node started");
    let address = address_of(first);

    assert_eq!(
        run(first, &["shared"]).unwrap().trim(),
        "No files are shared"
    );
    fs::write(first.join("a.txt"), "hello").unwrap();
    fs::write(first.join("b.txt"), "world").unwrap();
    let error = run(first, &["share", "c.txt", "--public"]).unwrap_err();
    assert!(error.contains("c.txt"), "{error}");
    // It has to be said who gets the files
    let error = run(first, &["share", "a.txt"]).unwrap_err();
    assert!(error.contains("--allow <PEER_ID>|--public"), "{error}");
    let both = ["share", "a.txt", "--public", "--allow", &id];
    assert!(run(first, &both).is_err());

    // Only our own node so far, which is nobody else
    let shared = run(first, &["share", "a.txt", "b.txt", "--allow", &id]).unwrap();
    let expected = format!("Sharing a.txt (5 B) with {id}\n");
    assert!(shared.starts_with(&expected), "{shared}");
    let found = run(second, &["search", "--from", &address]).unwrap();
    assert_eq!(found.trim(), "No files found");
    let both = ["--allow", &other_id, "--allow", &id];
    let mut peers = [id.as_str(), &other_id];
    peers.sort();
    let with_both = format!("with {}\n", peers.join(", "));
    let shared = run(first, &[&["share", "a.txt", "b.txt"][..], &both].concat()).unwrap();
    assert_eq!(shared.matches(&with_both).count(), 2, "{shared}");
    let line = shared.lines().nth(1).unwrap();
    let (_, file) = line.split_once("cipherstream get ").unwrap();
    let shared = run(first, &["shared"]).unwrap();
    assert!(
        shared.contains(file) && shared.contains("b.txt"),
        "{shared}"
    );
    let access = format!("shared {with_both}");
    assert_eq!(shared.matches(&access).count(), 2, "{shared}");

    let found = run(second, &["search", "c.txt", "--from", &address]).unwrap();
    assert_eq!(found.trim(), "No files found");
    let found = run(second, &["search", "A.TXT", "--from", &address]).unwrap();
    assert!(found.contains(file) && !found.contains("b.txt"), "{found}");
    let error = run(second, &["get", "a.txt"]).unwrap_err();
    assert!(error.contains("not the ID of a file"), "{error}");
    // These only make sense together
    for incomplete in ["--share", "--public"] {
        assert!(run(second, &["get", file, incomplete]).is_err());
    }
    let got = run(second, &[&["get", file, "--share"][..], &both].concat()).unwrap();
    let expected = format!("Received a.txt (5 B), published by {id}\n");
    let path = got.strip_prefix(&expected).unwrap().trim();
    assert_eq!(fs::read_to_string(second.join(path)).unwrap(), "hello");
    let transfers = run(second, &["transfers"]).unwrap();
    let publisher = format!("published by {id}");
    assert!(transfers.contains(&publisher), "{transfers}");
    let shared = run(second, &["shared"]).unwrap();
    assert!(shared.contains(&publisher), "{shared}");
    assert!(shared.contains(&access), "{shared}");
    run(second, &["share", path, "--public"]).unwrap();
    let shared = run(second, &["shared"]).unwrap();
    assert!(shared.contains("shared with everybody"), "{shared}");

    // Both a path and an ID will do
    let done = "Stopped sharing a.txt";
    assert_eq!(run(first, &["unshare", "a.txt"]).unwrap().trim(), done);
    assert_eq!(run(second, &["unshare", file]).unwrap().trim(), done);
    let error = run(second, &["get", file]).unwrap_err();
    assert!(error.contains("None of the peers"), "{error}");
}

#[test]
fn nodes_can_use_a_relay() {
    let (relay_dir, first) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (relay_dir, first) = (relay_dir.path(), first.path());
    assert!(run(relay_dir, &["relay", "--port", "0"]).is_err());

    // The relay has to know the peer ID before the node uses it
    let node = TestNode::start(first, &[]);
    let id = node.wait_for("Local peer id: ");
    drop(node);
    let relay = TestNode::run(relay_dir, &["relay", "--port", "0", "--allow", &id]);
    let address = relay.wait_for("Relay address: ");

    let node = TestNode::start(first, &["--relay", &address]);
    node.wait_for("Peers can connect through the relay ");
    // Nodes on the same computer find each other without this, so that it leads to the
    // node is tested elsewhere
    let relayed = format!("{address}/p2p-circuit/p2p/{id}");
    let status = run(first, &["status"]).unwrap();
    assert!(status.contains(&relayed), "{status}");

    // They would have the same peer ID
    assert!(run(relay_dir, &START).is_err());
    drop(node);
    let incomplete = address.split("/p2p/").next().unwrap();
    let error = run(first, &[&START[..], &["--relay", incomplete]].concat()).unwrap_err();
    assert!(error.contains("Not the address of a relay"), "{error}");
}

/// Wait until the only folder of the node that is running in `dir` is like this
fn wait_for_folder(dir: &Path, state: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let folders = run(dir, &["folder", "list"]).unwrap();
        if folders.contains(state) {
            return folders;
        }
        assert!(Instant::now() < deadline, "not {state}: {folders}");
        sleep(Duration::from_millis(50));
    }
}

#[test]
fn folders_can_be_shared_and_synced() {
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (first, second) = (first.path(), second.path());
    let node = TestNode::start(first, &[]);
    let id = node.wait_for("Local peer id: ");
    node.wait_for("Node started");
    let other = TestNode::start(second, &[]);
    other.wait_for("Node started");
    let address = address_of(first);

    let folders = run(first, &["folder", "list"]).unwrap();
    assert_eq!(folders.trim(), "No folders are shared or synced");
    let error = run(first, &["folder", "share", ".", "--public"]).unwrap_err();
    assert!(error.contains("which is secret"), "{error}");
    let sub = first.join("my notes").join("sub");
    fs::create_dir_all(&sub).unwrap();
    // Files that were changed just now wait until the next time
    let file = fs::File::create(sub.join("a.txt")).unwrap();
    let earlier = std::time::SystemTime::now() - Duration::from_secs(60);
    file.set_modified(earlier).unwrap();
    assert!(run(first, &["folder", "share", "my notes"]).is_err());
    let other_id = PeerId::random().to_string();
    let both = ["--allow", &id, "--allow", &other_id];
    run(
        first,
        &[&["folder", "share", "my notes"][..], &both].concat(),
    )
    .unwrap();
    let folders = run(first, &["folder", "list"]).unwrap();
    assert!(
        folders.contains(&id) && folders.contains(&other_id),
        "{folders}"
    );
    let shared = run(first, &["folder", "share", "my notes", "--public"]).unwrap();
    assert!(shared.contains(" as my notes with everybody\n"), "{shared}");
    let sync = format!("cipherstream folder sync {id} \"my notes\" FOLDER");
    assert!(shared.contains(&sync), "{shared}");
    let folders = wait_for_folder(first, " shared\n");
    assert!(folders.contains("0 B       1  my notes"), "{folders}");

    let sync = ["folder", "sync", &address, "my notes", "copy"];
    let error = run(second, &["folder", "sync", &address, "other", "copy"]).unwrap_err();
    assert!(error.contains("does not share a folder"), "{error}");
    assert!(!second.join("copy").exists());
    run(second, &sync).unwrap();
    let folders = wait_for_folder(second, "up to date");
    assert!(folders.contains(&format!("shared by {id}")), "{folders}");
    assert!(second.join("copy/sub/a.txt").exists());
    let error = run(second, &sync).unwrap_err();
    assert!(error.contains("synced already"), "{error}");

    let removed = run(second, &["folder", "remove", "copy"]).unwrap();
    assert!(removed.starts_with("Stopped syncing "), "{removed}");
    let removed = run(first, &["folder", "remove", "my notes"]).unwrap();
    assert!(removed.starts_with("Stopped sharing "), "{removed}");
    assert!(run(first, &["folder", "remove", "my notes"]).is_err());
    assert!(second.join("copy/sub/a.txt").exists() && sub.join("a.txt").exists());
}

#[test]
#[ignore = "starts real nodes, which need multicast to find each other"]
fn test_peer_discovery_and_transfer() {
    // Everything the test creates goes in here, and is removed with it. It is
    // declared before the nodes so that they are stopped first.
    let dir = tempfile::tempdir().unwrap();
    let contents = "This is a test file for integration testing";
    let sender_dir = dir.path().join("sender");
    let receiver_dir = dir.path().join("receiver");
    fs::create_dir(&sender_dir).unwrap();
    fs::create_dir(&receiver_dir).unwrap();
    fs::write(sender_dir.join("test_file.txt"), contents).unwrap();

    // The peer ID is logged first, but only a node that is listening has started
    let receiver = TestNode::start(&receiver_dir, &["--accept-all"]);
    let receiver_id = receiver.wait_for("Local peer id: ");
    receiver.wait_for("Node started");

    let sender = TestNode::start(&sender_dir, &[]);
    sender.wait_for("Node started");
    wait_until_connected(&sender_dir, &receiver_id);

    let sent = run(
        &sender_dir,
        &["send", "test_file.txt", "--to", &receiver_id],
    );
    assert!(sent.unwrap().starts_with("Sent test_file.txt"));
    let received = receiver_dir.join("downloads").join("test_file.txt");
    assert_eq!(fs::read_to_string(received).unwrap(), contents);
}
