//! Lets commands talk to the node that is running in the background.
//!
//! The node listens on a loopback port. It writes the port to a file in its data
//! directory, together with a token that proves that a client can read that file.
//! The client sends one line of JSON, and the node answers with one. After
//! [`Request::Send`], more lines follow that report the progress. The answer to
//! [`Request::Watch`] is a [`Snapshot`], followed by another one after each change.

use crate::core::{crypto, traits::DomainResult};
use crate::file_transfer::{Transfer, Transfers};
use crate::infrastructure::{
    data_dir::DataDir,
    network::{LibP2pNetworkService, NodeStatus, PeerStatus, parse_peer},
};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::error::Error;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, Take};
use tokio::net::{
    TcpListener, TcpStream,
    tcp::{OwnedReadHalf, OwnedWriteHalf},
};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, warn};

const FILE_NAME: &str = "control.json";

/// Limits for clients that have not proven yet that they may talk to us
const MAX_REQUEST_SIZE: u64 = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CLIENTS: usize = 64;

/// Clients that send a file, or watch the node, stay for long. They must not keep
/// out the others.
const MAX_FOLLOWERS: usize = 32;

/// Limits for what answers us, which is another program if the node was killed
/// and its port has been taken since. Looking up and dialing a peer can take more
/// than a minute.
const MAX_REPLY_SIZE: u64 = 16 * 1024 * 1024;
const REPLY_TIMEOUT: Duration = Duration::from_secs(120);

/// How often a client that stays hears from us, at most and at least
const MIN_REPORT_INTERVAL: Duration = Duration::from_millis(100);
const MAX_REPORT_INTERVAL: Duration = Duration::from_secs(30);

/// How often to look for changes that nothing tells us about, such as peers
const WATCH_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Serialize, Deserialize)]
enum Request {
    Status,
    Peers,
    Connect(String),
    Send { path: PathBuf, peer: String },
    Transfers,
    Answer { id: u64, accept: bool },
    Cancel(u64),
    Watch,
}

/// Everything there is to see about a running node
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub node: NodeStatus,
    pub peers: Vec<PeerStatus>,
    /// The oldest one first
    pub transfers: Vec<Transfer>,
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

/// What clients control
struct Services {
    network: Arc<LibP2pNetworkService>,
    transfers: Arc<Transfers>,
    followers: Semaphore,
}

impl ControlServer {
    pub async fn start(
        dir: &DataDir,
        network: Arc<LibP2pNetworkService>,
        transfers: Arc<Transfers>,
    ) -> DomainResult<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let endpoint = Endpoint {
            address: listener.local_addr()?,
            token: hex::encode(crypto::generate_key()?),
        };
        let file = dir.path().join(FILE_NAME);
        let contents = serde_json::to_vec(&endpoint)?;
        dir.write_private(FILE_NAME, &contents)
            .map_err(|e| format!("Failed to write {}: {e}", file.display()))?;
        let services = Services {
            network,
            transfers,
            followers: Semaphore::new(MAX_FOLLOWERS),
        };
        let task = serve(listener, endpoint.token.into(), services.into());
        let task = tokio::spawn(task);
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

async fn serve(listener: TcpListener, token: Arc<str>, services: Arc<Services>) {
    // Dropping this stops the tasks in it
    let mut clients = JoinSet::new();
    loop {
        while clients.try_join_next().is_some() {}
        if clients.len() >= MAX_CLIENTS {
            clients.join_next().await;
        }
        match listener.accept().await {
            Ok((stream, _)) => {
                let (token, services) = (token.clone(), services.clone());
                clients.spawn(async move {
                    if let Err(e) = answer(stream, &token, &services).await {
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

async fn answer(mut stream: TcpStream, token: &str, services: &Services) -> DomainResult<()> {
    let mut line = String::new();
    let mut reader = BufReader::new((&mut stream).take(MAX_REQUEST_SIZE));
    tokio::time::timeout(REQUEST_TIMEOUT, reader.read_line(&mut line)).await??;
    let message: Message = serde_json::from_str(&line)?;

    // Comparing hashes does not reveal how much of a guess was right
    let hash = |token: &str| digest(&SHA256, token.as_bytes());
    if hash(&message.token).as_ref() != hash(token).as_ref() {
        return Err("wrong token".into());
    }

    let (mut reader, mut writer) = stream.split();
    // Clients send nothing else, so this ends when they hang up
    let mut unexpected = [0];
    let mut hung_up = pin!(reader.read(&mut unexpected));

    let file = match message.request {
        Request::Send { path, peer } => Some((path, peer)),
        Request::Watch => None,
        request => {
            // Nobody wants a peer to be looked up any more then
            let result = tokio::select! {
                result = handle(request, services) => result,
                _ = hung_up => return Err("the client hung up".into()),
            };
            return write_reply(&mut writer, result).await;
        }
    };
    let Ok(_permit) = services.followers.try_acquire() else {
        let error = "Too many other commands are sending files or watching the node";
        return write_reply(&mut writer, Err(error.into())).await;
    };
    let Some((path, peer)) = file else {
        return tokio::select! {
            result = report_all(&mut writer, services) => result,
            _ = hung_up => Ok(()),
        };
    };
    let transfers = &services.transfers;
    let send = async { transfers.send(path, parse_peer(&peer)?).await };
    // If the client hangs up first, the file is not sent. It gets to know which one
    // it was.
    let id = tokio::select! {
        biased;
        id = send => match id {
            Ok(id) => id,
            Err(e) => return write_reply(&mut writer, Err(e)).await,
        },
        _ = &mut hung_up => return write_reply(&mut writer, Ok(Value::Null)).await,
    };
    if let Err(e) = write_reply(&mut writer, Ok(id.into())).await {
        // Nobody knows about this transfer. It could also have ended by now.
        let _ = transfers.cancel(id);
        return Err(e);
    }
    // From here on the file is sent whether or not somebody watches that
    tokio::select! {
        result = report(&mut writer, transfers, id) => result,
        _ = hung_up => Ok(()),
    }
}

async fn write_reply(
    stream: &mut (impl AsyncWrite + Unpin),
    result: DomainResult<Value>,
) -> DomainResult<()> {
    let mut line = serde_json::to_vec(&result.map_err(|e| e.to_string()))?;
    line.push(b'\n');
    // Fails if the client does not read
    Ok(tokio::time::timeout(REQUEST_TIMEOUT, stream.write_all(&line)).await??)
}

async fn handle(request: Request, services: &Services) -> DomainResult<Value> {
    let Services {
        network, transfers, ..
    } = services;
    Ok(match request {
        Request::Status => serde_json::to_value(network.status().await?)?,
        Request::Peers => serde_json::to_value(network.peers().await?)?,
        Request::Connect(peer) => {
            let peer = network.connect_to_peer(parse_peer(&peer)?).await?;
            serde_json::to_value(peer.to_string())?
        }
        Request::Send { .. } | Request::Watch => unreachable!("handled by the caller"),
        Request::Transfers => serde_json::to_value(transfers.list())?,
        Request::Answer { id, accept } => transfers.answer(id, accept)?.into(),
        Request::Cancel(id) => transfers.cancel(id)?.into(),
    })
}

/// Report every change of a transfer until it has ended
async fn report(
    stream: &mut (impl AsyncWrite + Unpin),
    transfers: &Transfers,
    id: u64,
) -> DomainResult<()> {
    let mut changes = transfers.changes();
    loop {
        changes.borrow_and_update();
        // It is not listed forever
        let transfer = transfers.get(id).ok_or("the transfer is gone")?;
        let ended = transfer.state.has_ended();
        write_reply(stream, Ok(serde_json::to_value(transfer)?)).await?;
        if ended {
            return Ok(());
        }
        tokio::time::sleep(MIN_REPORT_INTERVAL).await;
        // Either way it is time for the next report
        let _ = tokio::time::timeout(MAX_REPORT_INTERVAL, changes.changed()).await;
    }
}

/// Report every change of the node until the client hangs up
async fn report_all(
    stream: &mut (impl AsyncWrite + Unpin),
    services: &Services,
) -> DomainResult<()> {
    let Services {
        network, transfers, ..
    } = services;
    // Whoever watches can also be asked
    let _attendant = transfers.attend();
    let mut changes = transfers.changes();
    let mut reported: Option<(Snapshot, Instant)> = None;
    loop {
        changes.borrow_and_update();
        let snapshot = Snapshot {
            node: network.status().await?,
            peers: network.peers().await?,
            transfers: transfers.list(),
        };
        let is_news = reported
            .as_ref()
            .is_none_or(|(last, at)| *last != snapshot || at.elapsed() >= MAX_REPORT_INTERVAL);
        if is_news {
            write_reply(stream, Ok(serde_json::to_value(&snapshot)?)).await?;
            reported = Some((snapshot, Instant::now()));
        }
        tokio::time::sleep(MIN_REPORT_INTERVAL).await;
        let _ = tokio::time::timeout(WATCH_INTERVAL, changes.changed()).await;
    }
}

/// Pass the state of the node that is running in `dir` to `report`, now and after
/// each change. The node asks about files for as long as this runs, even if it
/// refuses them otherwise. Returns why this has ended.
pub async fn watch(dir: &Path, mut report: impl FnMut(Snapshot)) -> Box<dyn Error + Send + Sync> {
    let mut replies = match Replies::to(dir, Request::Watch).await {
        Ok(replies) => replies,
        Err(e) => return e,
    };
    loop {
        match next_reply(&mut replies.reader).await {
            Ok(snapshot) => report(snapshot),
            Err(e) => return e,
        }
    }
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

/// Have the node that is running in `dir` send a file to a peer ID or an address.
/// This passes every change to `report`, and returns how the transfer ended. That
/// is cancelled once `cancelled` ends.
pub async fn send_file(
    dir: &Path,
    path: PathBuf,
    peer: String,
    cancelled: impl Future,
    mut report: impl FnMut(&Transfer),
) -> DomainResult<Transfer> {
    let Replies {
        mut reader,
        mut writer,
    } = Replies::to(dir, Request::Send { path, peer }).await?;
    let mut cancelled = pin!(cancelled);

    let id = {
        let mut started = pin!(next_reply::<Option<u64>>(&mut reader));
        tokio::select! {
            id = &mut started => id?.ok_or("Cancelled")?,
            _ = &mut cancelled => {
                // The transfer can have been started just now
                let _ = writer.shutdown().await;
                let id = started.await.map_err(|e| {
                    format!("{e}. To see if the file is sent anyway, use: cipherstream transfers")
                })?;
                return Err(match id {
                    Some(id) => cancel_sending(dir, id).await,
                    None => "Cancelled".into(),
                });
            }
        }
    };

    loop {
        let transfer: Transfer = tokio::select! {
            transfer = next_reply(&mut reader) => transfer.map_err(|e| {
                format!("{e}. If it still runs, it goes on sending the file as transfer {id}")
            })?,
            _ = &mut cancelled => return Err(cancel_sending(dir, id).await),
        };
        report(&transfer);
        if transfer.state.has_ended() {
            return Ok(transfer);
        }
    }
}

/// Have the node that is running in `dir` send a file to a peer ID or an address.
/// Returns the ID of the transfer once there is a connection. If this is dropped
/// before it returns, the file is usually not sent, but the node can have started
/// just then.
pub async fn start_sending(dir: &Path, path: PathBuf, peer: String) -> DomainResult<u64> {
    let id: Option<u64> = send(dir, Request::Send { path, peer }).await?;
    Ok(id.ok_or("Cancelled")?)
}

/// Cancel a transfer, and return what to tell the user about that
async fn cancel_sending(dir: &Path, id: u64) -> Box<dyn Error + Send + Sync> {
    match cancel_transfer(dir, id).await {
        Ok(()) => "Cancelled".into(),
        Err(e) => {
            let hint = "To see if the file is still being sent, use: cipherstream transfers";
            format!("Failed to cancel transfer {id}: {e}. {hint}").into()
        }
    }
}

/// Get the transfers of the node that is running in `dir`
pub async fn transfers(dir: &Path) -> DomainResult<Vec<Transfer>> {
    send(dir, Request::Transfers).await
}

/// Accept or refuse a file that the node that is running in `dir` was offered
pub async fn answer_offer(dir: &Path, id: u64, accept: bool) -> DomainResult<()> {
    send(dir, Request::Answer { id, accept }).await
}

/// Cancel a transfer of the node that is running in `dir`
pub async fn cancel_transfer(dir: &Path, id: u64) -> DomainResult<()> {
    send(dir, Request::Cancel(id)).await
}

async fn send<T: DeserializeOwned>(dir: &Path, request: Request) -> DomainResult<T> {
    let mut replies = Replies::to(dir, request).await?;
    next_reply(&mut replies.reader).await
}

/// What a node answers to a request
struct Replies {
    reader: ReplyReader,
    /// Dropping this hangs up, which ends what the node is doing for us
    writer: OwnedWriteHalf,
}

type ReplyReader = BufReader<Take<OwnedReadHalf>>;

async fn next_reply<T: DeserializeOwned>(reader: &mut ReplyReader) -> DomainResult<T> {
    reader.get_mut().set_limit(MAX_REPLY_SIZE);
    let mut reply = String::new();
    let result = tokio::time::timeout(REPLY_TIMEOUT, reader.read_line(&mut reply)).await;
    // Otherwise the connection has ended, most likely along with the node
    if result.map_err(|_| "The node did not answer")?.is_err() || reply.is_empty() {
        return Err("The node stopped before it answered".into());
    }
    let reply: Result<T, String> =
        serde_json::from_str(&reply).map_err(|e| format!("The node sent a wrong answer: {e}"))?;
    Ok(reply?)
}

impl Replies {
    /// Send a request to the node that is running in `dir`
    async fn to(dir: &Path, request: Request) -> DomainResult<Self> {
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
        let Ok(Ok(stream)) = connection else {
            return Err(not_running().into());
        };
        let (reader, mut writer) = stream.into_split();

        let mut line = serde_json::to_vec(&Message { token, request })?;
        line.push(b'\n');
        // A request fits into the buffers of the connection. If this fails, then so
        // does reading the reply, which reports it.
        let _ = writer.write_all(&line).await;
        Ok(Self {
            reader: BufReader::new(reader.take(MAX_REPLY_SIZE)),
            writer,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_transfer::{AcceptPolicy, TransferState};
    use crate::infrastructure::{AppConfig, InMemoryEventPublisher};
    use crate::node::Node;
    use futures::stream::{FuturesUnordered, StreamExt};

    /// Start a node that does not look for others, such as those of other tests
    async fn start_node(dir: &Path) -> Node {
        let mut config = AppConfig {
            default_port: 0,
            data_directory: dir.into(),
            download_directory: dir.join("downloads"),
            ..AppConfig::default()
        };
        config.network.bootstrap_peers.clear();
        config.network.local_discovery = false;
        let publisher = Arc::new(InMemoryEventPublisher::new());
        let dir = DataDir::open(dir).unwrap();
        Node::start(Arc::new(config), publisher, dir, AcceptPolicy::default())
            .await
            .unwrap()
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
    async fn a_file_is_only_sent_if_the_client_gets_to_know() {
        let dir = tempfile::tempdir().unwrap();
        let node = start_node(dir.path()).await;
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"hello").unwrap();
        // Accepts connections, but does not answer
        let peer = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let peer = format!("/ip4/127.0.0.1/tcp/{}", peer.local_addr().unwrap().port());
        let cancel = Semaphore::new(0);
        let send = async || {
            let cancelled = cancel.acquire();
            let end = send_file(dir.path(), file.clone(), peer.clone(), cancelled, |_| ());
            end.await.unwrap_err().to_string()
        };

        // One more than can wait at a time
        let mut clients: FuturesUnordered<_> = (0..=MAX_FOLLOWERS).map(|_| send()).collect();
        let error = clients.next().await.unwrap();
        assert!(error.contains("Too many other commands"), "{error}");
        // The others do not keep out other commands
        assert!(transfers(dir.path()).await.unwrap().is_empty());
        cancel.close();
        while let Some(error) = clients.next().await {
            assert_eq!(error, "Cancelled");
        }
        assert!(node.transfers().list().is_empty());
    }

    #[tokio::test]
    async fn whoever_watches_sees_changes_and_is_asked() {
        let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let node = start_node(first.path()).await;
        let _other = start_node(second.path()).await;
        let mut address = None;
        wait_until(async || {
            let status = status(first.path()).await.unwrap();
            address = status.addresses.into_iter().next();
            address.is_some()
        })
        .await;
        let address = address.unwrap();
        let file = second.path().join("a.txt");
        std::fs::write(&file, b"hello").unwrap();
        let send = async || start_sending(second.path(), file.clone(), address.clone()).await;
        let state = async |id| {
            let transfers = transfers(second.path()).await.unwrap();
            let transfer = transfers.into_iter().find(|t| t.id == id);
            transfer.unwrap().state
        };

        // Nobody is there to ask
        let id = send().await.unwrap();
        wait_until(async || matches!(state(id).await, TransferState::Refused(_))).await;

        let (snapshots, mut latest) = tokio::sync::watch::channel(None);
        let watching = watch(first.path(), |snapshot| {
            snapshots.send_replace(Some(snapshot));
        });
        let watched = async {
            latest.changed().await.unwrap();
            let id = send().await.unwrap();
            let is_asking = |snapshot: &Option<Snapshot>| {
                let mut transfers = snapshot.iter().flat_map(|s| &s.transfers);
                transfers.any(|t| t.state == TransferState::Asking)
            };
            let asked = tokio::time::timeout(Duration::from_secs(20), latest.wait_for(is_asking));
            let snapshot = asked.await.unwrap().unwrap().clone().unwrap();
            assert!(snapshot.peers.iter().any(|peer| peer.connected));
            answer_offer(first.path(), snapshot.transfers[0].id, true)
                .await
                .unwrap();
            wait_until(async || state(id).await == TransferState::Done).await;
        };
        tokio::select! {
            error = watching => panic!("{error}"),
            () = watched => {}
        }

        // Nobody is there again, as soon as the node has noticed that
        wait_until(async || {
            let id = send().await.unwrap();
            let is_asked = || {
                let transfers = node.transfers().list();
                transfers.iter().any(|t| t.state == TransferState::Asking)
            };
            wait_until(async || is_asked() || state(id).await.has_ended()).await;
            // This fails if it was refused
            let cancelled = cancel_transfer(second.path(), id).await.is_ok();
            wait_until(async || !is_asked()).await;
            !cancelled
        })
        .await;

        // This stops the node as soon as there is something to see
        let mut node = Some(node);
        let watching = watch(first.path(), |_| drop(node.take()));
        let error = tokio::time::timeout(Duration::from_secs(20), watching).await;
        let error = error.unwrap().to_string();
        assert!(error.contains("stopped"), "{error}");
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
