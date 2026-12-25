//! Lets commands talk to the node that is running in the background.
//!
//! The node listens on a loopback port. It writes the port to a file in its data
//! directory, together with a token that proves that a client can read that file.
//! Client and node each send one line of JSON.

use crate::core::{crypto, traits::DomainResult};
use crate::infrastructure::{
    data_dir::DataDir,
    network::{LibP2pNetworkService, NodeStatus, PeerStatus, parse_peer},
};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, warn};

const FILE_NAME: &str = "control.json";

/// Limits for clients that have not proven yet that they may talk to us
const MAX_REQUEST_SIZE: u64 = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CLIENTS: usize = 64;

/// Limits for what answers us, which is another program if the node was killed
/// and its port has been taken since. Looking up and dialing a peer can take more
/// than a minute.
const MAX_REPLY_SIZE: u64 = 16 * 1024 * 1024;
const REPLY_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Serialize, Deserialize)]
enum Request {
    Status,
    Peers,
    Connect(String),
}

/// How to reach a running node
#[derive(Serialize, Deserialize)]
struct Endpoint {
    address: SocketAddr,
    token: String,
}

#[derive(Serialize, Deserialize)]
struct Message {
    token: String,
    request: Request,
}

/// Answers clients until it is dropped
pub struct ControlServer {
    file: PathBuf,
    contents: Vec<u8>,
    task: JoinHandle<()>,
}

impl ControlServer {
    pub async fn start(dir: &DataDir, node: Arc<LibP2pNetworkService>) -> DomainResult<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let endpoint = Endpoint {
            address: listener.local_addr()?,
            token: hex::encode(crypto::generate_key()?),
        };
        let file = dir.path().join(FILE_NAME);
        let contents = serde_json::to_vec(&endpoint)?;
        dir.write_private(FILE_NAME, &contents)
            .map_err(|e| format!("Failed to write {}: {e}", file.display()))?;
        let task = tokio::spawn(serve(listener, endpoint.token.into(), node));
        Ok(Self {
            file,
            contents,
            task,
        })
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.task.abort();
        // It belongs to another node if our directory was moved in the meantime
        if std::fs::read(&self.file).is_ok_and(|contents| contents == self.contents) {
            // If this fails, clients find out that nobody is listening any more
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

async fn serve(listener: TcpListener, token: Arc<str>, node: Arc<LibP2pNetworkService>) {
    // Dropping this stops the tasks in it
    let mut clients = JoinSet::new();
    loop {
        while clients.try_join_next().is_some() {}
        if clients.len() >= MAX_CLIENTS {
            clients.join_next().await;
        }
        match listener.accept().await {
            Ok((stream, _)) => {
                let (token, node) = (token.clone(), node.clone());
                clients.spawn(async move {
                    if let Err(e) = answer(stream, &token, &node).await {
                        debug!("Control client failed: {e}");
                    }
                });
            }
            Err(e) => {
                warn!("Failed to accept a control client: {e}");
                // For example out of file descriptors, so do not retry at once
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn answer(
    mut stream: TcpStream,
    token: &str,
    node: &LibP2pNetworkService,
) -> DomainResult<()> {
    let mut line = String::new();
    let mut reader = BufReader::new((&mut stream).take(MAX_REQUEST_SIZE));
    tokio::time::timeout(REQUEST_TIMEOUT, reader.read_line(&mut line)).await??;
    let message: Message = serde_json::from_str(&line)?;

    // Comparing hashes does not reveal how much of a guess was right
    let hash = |token: &str| digest(&SHA256, token.as_bytes());
    if hash(&message.token).as_ref() != hash(token).as_ref() {
        return Err("wrong token".into());
    }

    let reply = handle(message.request, node)
        .await
        .map_err(|e| e.to_string());
    let mut line = serde_json::to_vec(&reply)?;
    line.push(b'\n');
    stream.write_all(&line).await?;
    Ok(())
}

async fn handle(request: Request, node: &LibP2pNetworkService) -> DomainResult<Value> {
    Ok(match request {
        Request::Status => serde_json::to_value(node.status().await?)?,
        Request::Peers => serde_json::to_value(node.peers().await?)?,
        Request::Connect(peer) => {
            let peer = node.connect_to_peer(parse_peer(&peer)?).await?;
            serde_json::to_value(peer.to_string())?
        }
    })
}

/// Get the peer ID and addresses of the node that is running in `dir`
pub async fn status(dir: &Path) -> DomainResult<NodeStatus> {
    send(dir, Request::Status).await
}

/// Get the peers of the node that is running in `dir`
pub async fn peers(dir: &Path) -> DomainResult<Vec<PeerStatus>> {
    send(dir, Request::Peers).await
}

/// Connect the node that is running in `dir` to a peer ID or an address, and
/// return the ID of that peer
pub async fn connect(dir: &Path, peer: String) -> DomainResult<String> {
    send(dir, Request::Connect(peer)).await
}

async fn send<T: DeserializeOwned>(dir: &Path, request: Request) -> DomainResult<T> {
    let not_running = || {
        format!(
            "No node is running in {}. Start one with: cipherstream start",
            dir.display()
        )
    };
    let file = dir.join(FILE_NAME);
    let endpoint = std::fs::read(&file).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => not_running(),
        _ => format!("Failed to read {}: {e}", file.display()),
    })?;
    let Endpoint { address, token } = serde_json::from_slice(&endpoint)?;
    // The file can be a leftover of a node that was killed
    let connection = tokio::time::timeout(REQUEST_TIMEOUT, TcpStream::connect(address)).await;
    let Ok(Ok(mut stream)) = connection else {
        return Err(not_running().into());
    };

    let mut line = serde_json::to_vec(&Message { token, request })?;
    line.push(b'\n');
    let mut reply = String::new();
    let exchange = async {
        stream.write_all(&line).await?;
        let mut reader = BufReader::new(stream.take(MAX_REPLY_SIZE));
        reader.read_line(&mut reply).await
    };
    let exchange = tokio::time::timeout(REPLY_TIMEOUT, exchange).await;
    // Otherwise the connection has ended, most likely along with the node
    if exchange.map_err(|_| "The node did not answer")?.is_err() || reply.is_empty() {
        return Err("The node stopped before it answered".into());
    }
    let reply: Result<T, String> =
        serde_json::from_str(&reply).map_err(|e| format!("The node sent a wrong answer: {e}"))?;
    Ok(reply?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::{AppConfig, InMemoryEventPublisher};
    use crate::node::Node;

    /// Start a node that stays off the public DHT
    async fn start_node(dir: &Path) -> Node {
        let mut config = AppConfig {
            default_port: 0,
            ..AppConfig::default()
        };
        config.network.bootstrap_peers.clear();
        let publisher = Arc::new(InMemoryEventPublisher::new());
        let dir = DataDir::open(dir).unwrap();
        Node::start(Arc::new(config), publisher, dir).await.unwrap()
    }

    /// Fail, rather than wait forever, if `done` never becomes true
    async fn wait_until(mut done: impl AsyncFnMut() -> bool) {
        let done = async {
            while !done().await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let done = tokio::time::timeout(Duration::from_secs(20), done).await;
        done.expect("timed out");
    }

    fn endpoint(dir: &Path) -> Endpoint {
        serde_json::from_slice(&std::fs::read(dir.join(FILE_NAME)).unwrap()).unwrap()
    }

    /// Send raw bytes, and return the whole answer
    async fn send_raw(address: SocketAddr, bytes: &[u8]) -> String {
        let mut stream = TcpStream::connect(address).await.unwrap();
        // The node can hang up before it has read everything
        let _ = stream.write_all(bytes).await;
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer).await;
        answer
    }

    #[tokio::test]
    async fn commands_control_the_running_node() {
        let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let _nodes = (
            start_node(first.path()).await,
            start_node(second.path()).await,
        );

        let mut other = status(second.path()).await.unwrap();
        wait_until(async || {
            other = status(second.path()).await.unwrap();
            !other.addresses.is_empty()
        })
        .await;
        let connected = connect(first.path(), other.addresses[0].clone()).await;
        assert_eq!(connected.unwrap(), other.peer_id);
        // Now the peer ID is enough
        let connected = connect(first.path(), other.peer_id.clone()).await;
        assert_eq!(connected.unwrap(), other.peer_id);

        let peers = peers(first.path()).await.unwrap();
        assert!(peers.iter().any(|p| p.id == other.peer_id && p.connected));

        for invalid in ["", "nonsense", "/nonsense", "/ip4/127.0.0.1/tcp/1"] {
            assert!(connect(first.path(), invalid.into()).await.is_err());
        }
    }

    #[tokio::test]
    async fn clients_need_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let _node = start_node(dir.path()).await;
        let Endpoint { address, token } = endpoint(dir.path());

        let message = |token: &str| format!(r#"{{"token":"{token}","request":"Status"}}"#) + "\n";
        assert!(
            send_raw(address, message(&token).as_bytes())
                .await
                .contains("peer_id")
        );
        assert_eq!(send_raw(address, message("").as_bytes()).await, "");
        assert_eq!(send_raw(address, message("wrong").as_bytes()).await, "");
        // Which a website could make a browser send
        let post = b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n{}\n";
        assert_eq!(send_raw(address, post).await, "");
        let endless = vec![b'x'; 2 * MAX_REQUEST_SIZE as usize];
        assert_eq!(send_raw(address, &endless).await, "");
    }

    #[tokio::test]
    async fn without_a_node_commands_say_so() {
        let dir = tempfile::tempdir().unwrap();
        let error = status(dir.path()).await.unwrap_err().to_string();
        assert!(error.contains("No node is running"), "{error}");

        let node = start_node(dir.path()).await;
        let leftover = std::fs::read(dir.path().join(FILE_NAME)).unwrap();
        drop(node);
        assert!(!dir.path().join(FILE_NAME).exists());

        // As if the node had been killed. Its port closes shortly after the drop.
        let Endpoint { address, .. } = serde_json::from_slice(&leftover).unwrap();
        wait_until(async || TcpStream::connect(address).await.is_err()).await;
        std::fs::write(dir.path().join(FILE_NAME), leftover).unwrap();
        let error = status(dir.path()).await.unwrap_err().to_string();
        assert!(error.contains("No node is running"), "{error}");
    }
}
