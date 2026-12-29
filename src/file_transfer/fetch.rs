//! Gets the data of a file from all peers that have it, at the same time.

use super::files::{ChunkHashes, printable};
use super::types::{ContentId, DataReply, DataRequest};
use crate::infrastructure::network::{LibP2pNetworkService, RequestError};
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use libp2p::PeerId;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// How many chunks of a file are requested from a peer at a time, so that the
/// connection is busy while we wait for the next one
pub(crate) const CHUNKS_AT_ONCE: usize = 4;

/// How many chunks of a file can be on their way from all peers together, as each
/// takes up memory. Slow ones do not count, so that they do not keep out others.
const MAX_EXPECTED: usize = 32;

/// After how long to ask yet another peer for a chunk, once there are no others
/// left. Otherwise a single slow one could hold up the end of a file.
const SLOW: Duration = Duration::from_secs(5);

/// Why data did not arrive
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum FetchError {
    /// Trying again later may help
    #[error("{0}")]
    Interrupted(String),
    /// The data is not usable
    #[error("{0}")]
    Failed(String),
}

impl From<RequestError> for FetchError {
    fn from(error: RequestError) -> Self {
        match error {
            RequestError::Lost(_) => Self::Interrupted(error.to_string()),
            RequestError::Unsupported => Self::Failed(error.to_string()),
        }
    }
}

/// Reaches the peers. The tests have their own.
pub trait Network: Send + Sync + 'static {
    fn request(
        &self,
        peer: PeerId,
        request: DataRequest,
    ) -> impl Future<Output = Result<DataReply, RequestError>> + Send;
}

impl Network for LibP2pNetworkService {
    fn request(
        &self,
        peer: PeerId,
        request: DataRequest,
    ) -> impl Future<Output = Result<DataReply, RequestError>> + Send {
        self.request_data(peer, request)
    }
}

/// The peers that have a file. One that fails is not asked again.
pub struct Sources<'a, N> {
    network: Arc<N>,
    file: ContentId,
    peers: Vec<PeerId>,
    /// Those whose data was not usable, so that they are not added again
    bad: &'a mut HashSet<PeerId>,
    /// What to report once there are no peers left
    error: Option<FetchError>,
}

impl<'a, N: Network> Sources<'a, N> {
    pub fn new(
        network: Arc<N>,
        file: ContentId,
        peers: Vec<PeerId>,
        bad: &'a mut HashSet<PeerId>,
    ) -> Self {
        Self {
            network,
            file,
            peers,
            bad,
            error: None,
        }
    }

    /// The peers that there are to ask
    pub fn peers(&self) -> &[PeerId] {
        &self.peers
    }

    /// Also ask this peer from now on
    pub fn add(&mut self, peer: PeerId) {
        if !self.peers.contains(&peer) && !self.bad.contains(&peer) {
            self.peers.push(peer);
        }
    }

    fn remove(&mut self, peer: PeerId, error: FetchError) {
        self.peers.retain(|other| *other != peer);
        let may_come_back = matches!(error, FetchError::Interrupted(_));
        if !may_come_back {
            self.bad.insert(peer);
        }
        // As long as one of them may come back, all is not lost
        if may_come_back || !matches!(self.error, Some(FetchError::Interrupted(_))) {
            self.error = Some(error);
        }
    }

    fn error(&self) -> FetchError {
        let none = || FetchError::Interrupted("no peer has the file".into());
        self.error.clone().unwrap_or_else(none)
    }

    /// Get the hashes of the file from the first peer that has them. `size` is what
    /// each peer says about its size, which only fits the hashes if it is true.
    pub async fn hashes(
        &mut self,
        size: impl Fn(&PeerId) -> u64,
    ) -> Result<ChunkHashes, FetchError> {
        let mut requests = FuturesUnordered::new();
        for peer in self.peers.clone() {
            let (network, file, size) = (self.network.clone(), self.file, size(&peer));
            requests.push(async move { (peer, hashes_from(&*network, peer, file, size).await) });
            // The next one is asked as well if this one fails, or takes long
            if let Ok(Some((peer, result))) = tokio::time::timeout(SLOW, requests.next()).await {
                match result {
                    Ok(hashes) => return Ok(hashes),
                    Err(e) => self.remove(peer, e),
                }
            }
        }
        while let Some((peer, result)) = requests.next().await {
            match result {
                Ok(hashes) => return Ok(hashes),
                Err(e) => self.remove(peer, e),
            }
        }
        Err(self.error())
    }
}

async fn hashes_from(
    network: &impl Network,
    peer: PeerId,
    file: ContentId,
    size: u64,
) -> Result<ChunkHashes, FetchError> {
    let mut pages = Vec::new();
    for page in 0..ChunkHashes::page_count(size) {
        let page = page as u32;
        pages.push(fetch(network, peer, DataRequest::Hashes { file, page }).await?);
    }
    ChunkHashes::from_pages(size, &pages)
        .filter(|hashes| hashes.id() == file)
        .ok_or_else(|| FetchError::Failed("the sender sent wrong hashes".into()))
}

type Reply = (PeerId, usize, Result<Vec<u8>, FetchError>);

/// Gets the chunks of a file that are missing
pub struct Chunks<'a, N> {
    pub sources: Sources<'a, N>,
    /// Those that nobody was asked for
    waiting: VecDeque<usize>,
    /// Which peers were asked for the others, and when the last one was
    requested: BTreeMap<usize, (Vec<PeerId>, Instant)>,
    /// Can include chunks that came from another peer in the meantime
    requests: FuturesUnordered<BoxFuture<'static, Reply>>,
    requests_by_peer: HashMap<PeerId, usize>,
}

impl<'a, N: Network> Chunks<'a, N> {
    pub fn new(sources: Sources<'a, N>, missing: Vec<usize>) -> Self {
        Self {
            sources,
            waiting: missing.into(),
            requested: BTreeMap::new(),
            requests: FuturesUnordered::new(),
            requests_by_peer: HashMap::new(),
        }
    }

    /// Get another chunk, or nothing if there are no more. They come in any order,
    /// but always match their hashes. `received` is how many bytes there are so
    /// far. Nothing is lost if this is dropped before it returns.
    pub async fn next(
        &mut self,
        hashes: &ChunkHashes,
        received: u64,
    ) -> Result<Option<(usize, Vec<u8>)>, FetchError> {
        while !self.waiting.is_empty() || !self.requested.is_empty() {
            if self.sources.peers.is_empty() {
                return Err(self.sources.error());
            }
            self.request_more(received);
            // Now and then, somebody else has to be asked for a chunk
            let reply = tokio::time::timeout(SLOW / 5, self.requests.next()).await;
            let (peer, index, result) = match reply {
                Err(_) => continue,
                Ok(Some(reply)) => reply,
                // There is always one, as any peer can be asked for something
                Ok(None) => return Err(self.sources.error()),
            };
            if let Some(count) = self.requests_by_peer.get_mut(&peer) {
                *count -= 1;
            }
            match result {
                Ok(chunk) if hashes.matches(index, &chunk) => {
                    // Otherwise another peer was faster
                    if self.requested.remove(&index).is_some() {
                        return Ok(Some((index, chunk)));
                    }
                }
                Ok(_) => {
                    let error = "the sender sent wrong data";
                    self.remove_source(peer, FetchError::Failed(error.into()));
                }
                Err(e) => self.remove_source(peer, e),
            }
        }
        Ok(None)
    }

    fn remove_source(&mut self, peer: PeerId, error: FetchError) {
        self.sources.remove(peer, error);
        // Others have to get these now
        let waiting = &mut self.waiting;
        self.requested.retain(|index, (peers, _)| {
            peers.retain(|other| *other != peer);
            if peers.is_empty() {
                waiting.push_front(*index);
            }
            !peers.is_empty()
        });
    }

    /// Keep all peers busy
    fn request_more(&mut self, received: u64) {
        let is_slow = |(_, since): &&(_, Instant)| since.elapsed() >= SLOW;
        let slow = self.requested.values().filter(is_slow).count();
        let mut expected = self.requested.len() - slow;
        // In turns, so that the last chunks are not all requested from the same one
        for _ in 0..CHUNKS_AT_ONCE {
            for peer in self.sources.peers.clone() {
                if expected >= MAX_EXPECTED {
                    return;
                }
                let count = self.requests_by_peer.entry(peer).or_default();
                if *count >= CHUNKS_AT_ONCE {
                    continue;
                }
                let next = self.waiting.pop_front();
                let Some(index) = next.or_else(|| slow_one(&self.requested, peer)) else {
                    continue;
                };
                *count += 1;
                expected += 1;
                let now = Instant::now();
                let (peers, since) = self.requested.entry(index).or_insert((vec![], now));
                peers.push(peer);
                *since = now;

                let request = DataRequest::Chunk {
                    file: self.sources.file,
                    index: index as u32,
                    received,
                };
                let network = self.sources.network.clone();
                self.requests.push(Box::pin(async move {
                    (peer, index, fetch(&*network, peer, request).await)
                }));
                // It is the turn of the others next, in case there are many
                self.sources.peers.retain(|other| *other != peer);
                self.sources.peers.push(peer);
            }
        }
    }
}

/// A chunk that takes long to arrive, but that this peer was not asked for
fn slow_one(requested: &BTreeMap<usize, (Vec<PeerId>, Instant)>, peer: PeerId) -> Option<usize> {
    let mut requested = requested.iter();
    let slow =
        requested.find(|(_, (peers, since))| since.elapsed() >= SLOW && !peers.contains(&peer));
    slow.map(|(index, _)| *index)
}

async fn fetch(
    network: &impl Network,
    peer: PeerId,
    request: DataRequest,
) -> Result<Vec<u8>, FetchError> {
    match network.request(peer, request).await? {
        DataReply::Data(data) => Ok(data),
        DataReply::NotOffered => {
            let error = "the sender does not offer the file any more";
            Err(FetchError::Interrupted(error.into()))
        }
        DataReply::Refused(reason) => Err(FetchError::Failed(printable(&reason))),
        DataReply::Withdrawn | DataReply::Files(_) | DataReply::Folder { .. } => {
            Err(FetchError::Failed("the sender sent a wrong reply".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::files::SourceFile;
    use super::super::types::CHUNK_SIZE;
    use super::*;
    use std::sync::Mutex;

    #[derive(Clone, Copy, PartialEq)]
    enum Behavior {
        /// Answers after some time
        Takes(Duration),
        IsLostAfter(usize),
        SendsWrongData,
        NeverSendsHashes,
    }

    /// Peers that have a file, or pretend to
    struct Peers {
        chunks: Vec<Vec<u8>>,
        hashes: ChunkHashes,
        behaviors: HashMap<PeerId, Behavior>,
        requests: Mutex<Vec<(PeerId, usize)>>,
    }

    impl Peers {
        fn new(chunk_count: usize, behaviors: &[Behavior]) -> (Arc<Self>, Vec<PeerId>) {
            let chunk = |index| vec![index as u8; CHUNK_SIZE];
            let chunks: Vec<_> = (0..chunk_count).map(chunk).collect();
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), chunks.concat()).unwrap();
            let source = SourceFile::new(file.path().into()).unwrap();
            let peers: Vec<_> = behaviors.iter().map(|_| PeerId::random()).collect();
            let network = Self {
                chunks,
                hashes: source.hash(|_| Ok(())).unwrap(),
                behaviors: peers
                    .iter()
                    .copied()
                    .zip(behaviors.iter().copied())
                    .collect(),
                requests: Mutex::default(),
            };
            (Arc::new(network), peers)
        }

        /// How often a peer was asked for a chunk
        fn requests_to(&self, peer: PeerId) -> usize {
            let requests = self.requests.lock().unwrap();
            requests.iter().filter(|(other, _)| *other == peer).count()
        }
    }

    impl Network for Peers {
        async fn request(
            &self,
            peer: PeerId,
            request: DataRequest,
        ) -> Result<DataReply, RequestError> {
            let DataRequest::Chunk { index, .. } = request else {
                let DataRequest::Hashes { page, .. } = request else {
                    panic!("{request:?}");
                };
                return Ok(match self.behaviors[&peer] {
                    Behavior::SendsWrongData => DataReply::Data(vec![0; 32]),
                    Behavior::NeverSendsHashes => std::future::pending().await,
                    _ => DataReply::Data(self.hashes.page(page as usize).unwrap()),
                });
            };
            let index = index as usize;
            self.requests.lock().unwrap().push((peer, index));
            match self.behaviors[&peer] {
                Behavior::Takes(time) => tokio::time::sleep(time).await,
                Behavior::IsLostAfter(count) if self.requests_to(peer) > count => {
                    return Err(RequestError::Lost("gone".into()));
                }
                Behavior::IsLostAfter(_) | Behavior::NeverSendsHashes => {}
                Behavior::SendsWrongData => return Ok(DataReply::Data(vec![7; CHUNK_SIZE])),
            }
            Ok(DataReply::Data(self.chunks[index].clone()))
        }
    }

    /// Get all chunks, each of them once
    async fn fetch_all(network: &Arc<Peers>, peers: &[PeerId]) -> Result<(), FetchError> {
        let (id, mut bad) = (network.hashes.id(), HashSet::new());
        let mut sources = Sources::new(network.clone(), id, peers.to_vec(), &mut bad);
        let hashes = sources.hashes(|_| network.hashes.size()).await?;
        let mut missing: Vec<_> = (0..network.chunks.len()).collect();
        let mut chunks = Chunks::new(sources, missing.clone());
        while let Some((index, chunk)) = chunks.next(&hashes, 0).await? {
            assert!(chunk == network.chunks[index]);
            assert!(missing.contains(&index), "{index} came twice");
            missing.retain(|other| *other != index);
        }
        assert!(missing.is_empty(), "{missing:?}");
        Ok(())
    }

    const FAST: Behavior = Behavior::Takes(Duration::from_millis(10));

    #[tokio::test(start_paused = true)]
    async fn all_peers_do_their_share() {
        let (network, peers) = Peers::new(24, &[FAST, FAST, FAST]);
        fetch_all(&network, &peers).await.unwrap();
        for peer in peers {
            assert_eq!(network.requests_to(peer), 8);
        }

        // A faster one does more, and nothing is requested twice without a reason
        let slower = Behavior::Takes(Duration::from_millis(100));
        let (network, peers) = Peers::new(40, &[FAST, slower]);
        fetch_all(&network, &peers).await.unwrap();
        let [fast, slow] = [peers[0], peers[1]].map(|peer| network.requests_to(peer));
        assert_eq!(fast + slow, 40);
        assert!(fast > 5 * slow, "{fast} {slow}");
    }

    #[tokio::test(start_paused = true)]
    async fn peers_that_fail_are_replaced() {
        let stuck = Behavior::Takes(Duration::from_secs(60 * 60));
        let others = [
            Behavior::SendsWrongData,
            Behavior::IsLostAfter(3),
            stuck,
            FAST,
        ];
        let (network, peers) = Peers::new(20, &others);
        let start = Instant::now();
        fetch_all(&network, &peers).await.unwrap();
        assert!(start.elapsed() < 3 * SLOW, "{:?}", start.elapsed());
        // It was not asked again
        assert_eq!(network.requests_to(peers[0]), 0);
        assert_eq!(network.requests_to(peers[2]), CHUNKS_AT_ONCE);
    }

    #[tokio::test(start_paused = true)]
    async fn it_fails_once_nobody_is_left() {
        let (network, peers) = Peers::new(2, &[]);
        let error = fetch_all(&network, &peers).await.unwrap_err();
        assert_eq!(
            error,
            FetchError::Interrupted("no peer has the file".into())
        );

        // The one that was lost can come back, even if the other failed later
        let behaviors = [Behavior::IsLostAfter(1), Behavior::SendsWrongData];
        let (network, mut peers) = Peers::new(20, &behaviors);
        for _ in 0..2 {
            let error = fetch_all(&network, &peers).await.unwrap_err();
            assert!(matches!(error, FetchError::Interrupted(_)), "{error:?}");
            peers.reverse();
        }

        let (network, peers) = Peers::new(2, &[Behavior::SendsWrongData]);
        let error = fetch_all(&network, &peers).await.unwrap_err();
        assert!(matches!(error, FetchError::Failed(_)), "{error:?}");
    }

    #[tokio::test]
    async fn a_bad_peer_is_not_added_again() {
        let (network, peers) = Peers::new(1, &[Behavior::SendsWrongData, FAST]);
        let (id, mut bad) = (network.hashes.id(), HashSet::new());
        let mut sources = Sources::new(network.clone(), id, peers.clone(), &mut bad);
        sources.hashes(|_| network.hashes.size()).await.unwrap();
        sources.add(peers[0]);
        sources.add(peers[1]);
        assert_eq!(sources.peers, [peers[1]]);
        assert_eq!(bad, HashSet::from([peers[0]]));
    }

    #[tokio::test(start_paused = true)]
    async fn hashes_come_from_a_peer_that_answers_and_knows_the_size() {
        let (network, peers) = Peers::new(2, &[Behavior::NeverSendsHashes, FAST, FAST]);
        let (id, size) = (network.hashes.id(), network.hashes.size());
        let mut bad = HashSet::new();
        let mut sources = Sources::new(network.clone(), id, peers.clone(), &mut bad);
        let start = Instant::now();
        let wrong = peers[1];
        let sizes = |peer: &PeerId| if *peer == wrong { 1 } else { size };
        let hashes = sources.hashes(sizes).await.unwrap();
        assert_eq!(hashes.size(), size);
        assert!(start.elapsed() < 2 * SLOW, "{:?}", start.elapsed());
        assert_eq!(sources.peers, [peers[0], peers[2]]);
    }

    #[tokio::test(start_paused = true)]
    async fn there_is_a_limit_for_all_peers_together() {
        let slow = Behavior::Takes(SLOW / 2);
        let (network, peers) = Peers::new(100, &[slow; 20]);
        let most = async {
            tokio::time::sleep(SLOW / 4).await;
            network.requests.lock().unwrap().len()
        };
        let (result, most) = tokio::join!(fetch_all(&network, &peers), most);
        result.unwrap();
        assert_eq!(most, MAX_EXPECTED);

        // Even if there are more peers than that, everyone gets a turn
        let (network, peers) = Peers::new(100, &[FAST; 50]);
        fetch_all(&network, &peers).await.unwrap();
        assert!(peers.iter().all(|peer| network.requests_to(*peer) == 2));

        // But those that do not answer do not keep out others
        let stuck = Behavior::Takes(Duration::from_secs(60 * 60));
        let mut behaviors = [stuck; 20];
        behaviors[19] = FAST;
        let (network, peers) = Peers::new(100, &behaviors);
        let start = Instant::now();
        fetch_all(&network, &peers).await.unwrap();
        assert!(start.elapsed() < 5 * SLOW, "{:?}", start.elapsed());
    }
}
