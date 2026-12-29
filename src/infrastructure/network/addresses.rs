//! Reading and judging the addresses of peers.

use super::behaviour::Kademlia;
use crate::core::traits::DomainResult;
use libp2p::{Multiaddr, PeerId, multiaddr::Protocol};

/// Addresses kept per peer in the Kademlia routing table
const MAX_ADDRESSES_PER_PEER: usize = 8;

/// Enter the addresses a peer advertises into the routing table, replacing its
/// oldest ones once there are too many.
pub(super) fn update_addresses(
    kademlia: &mut Kademlia,
    peer: PeerId,
    listen_addrs: Vec<Multiaddr>,
) {
    let mut advertised: Vec<Multiaddr> = Vec::new();
    for addr in listen_addrs {
        if let Ok(addr) = addr.with_p2p(peer)
            && is_dialable(&addr)
            && !advertised.contains(&addr)
            && advertised.len() < MAX_ADDRESSES_PER_PEER
        {
            advertised.push(addr);
        }
    }
    if advertised.is_empty() {
        return;
    }

    let mut known: Vec<Multiaddr> = Vec::new();
    if let Some(bucket) = kademlia.kbucket(peer) {
        for entry in bucket.iter().filter(|e| *e.node.key.preimage() == peer) {
            known.extend(entry.node.value.iter().cloned());
        }
    }
    if known.is_empty() {
        // The peer may still be waiting for a place in a full bucket. How many
        // addresses it has there is not visible, so start over.
        kademlia.remove_peer(&peer);
    }

    let stale: Vec<_> = known.iter().filter(|a| !advertised.contains(a)).collect();
    let excess = (stale.len() + advertised.len()).saturating_sub(MAX_ADDRESSES_PER_PEER);
    for addr in &advertised {
        kademlia.add_address(&peer, addr.clone());
    }
    for addr in stale.into_iter().take(excess) {
        kademlia.remove_address(&peer, addr);
    }
}

/// Whether our transport can reach this address, which ends in a peer ID, from
/// another machine
fn is_dialable(addr: &Multiaddr) -> bool {
    let mut parts = addr.iter();
    let host = match parts.next() {
        Some(Protocol::Ip4(ip)) => !ip.is_loopback() && !ip.is_unspecified(),
        Some(Protocol::Ip6(ip)) => !ip.is_loopback() && !ip.is_unspecified(),
        Some(Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_)) => true,
        _ => false,
    };
    host && matches!(parts.next(), Some(Protocol::Tcp(_)))
        && matches!(parts.next(), Some(Protocol::P2p(_)))
        && parts.next().is_none()
}

/// Read a peer that a user entered, either as a peer ID or as an address
pub fn parse_peer(peer: &str) -> DomainResult<Multiaddr> {
    if peer.starts_with('/') {
        Ok(peer
            .parse()
            .map_err(|e| format!("Not a valid address: {peer} ({e})"))?)
    } else {
        let peer_id: PeerId = peer
            .parse()
            .map_err(|e| format!("Not a valid peer ID: {peer} ({e})"))?;
        Ok(Protocol::P2p(peer_id).into())
    }
}

/// The peer ID at the end of an address, if it has one
pub(super) fn peer_id_of(addr: &Multiaddr) -> Option<PeerId> {
    match addr.iter().last() {
        Some(Protocol::P2p(peer_id)) => Some(peer_id),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libp2p::kad;

    #[test]
    fn a_peer_cannot_fill_the_routing_table_with_addresses() {
        let local = PeerId::random();
        let peer = PeerId::random();
        let mut kademlia = Kademlia::new(local, kad::store::MemoryStore::new(local));
        let addresses = |kademlia: &mut Kademlia| -> Vec<Multiaddr> {
            let bucket = kademlia.kbucket(peer).unwrap();
            bucket
                .iter()
                .flat_map(|e| e.node.value.iter().cloned().collect::<Vec<_>>())
                .collect()
        };
        let addr = |host: u8, port: u16| -> Multiaddr {
            format!("/ip4/192.0.2.{host}/tcp/{port}").parse().unwrap()
        };

        // Few addresses are all kept, also when they are no longer advertised
        update_addresses(&mut kademlia, peer, vec![addr(1, 1)]);
        update_addresses(&mut kademlia, peer, vec![addr(1, 2)]);
        assert_eq!(addresses(&mut kademlia).len(), 2);

        for host in 2..50 {
            let advertised = (1..50).map(|port| addr(host, port)).collect();
            update_addresses(&mut kademlia, peer, advertised);
            let kept = addresses(&mut kademlia);
            assert_eq!(kept.len(), MAX_ADDRESSES_PER_PEER);
            assert!(kept.contains(&addr(host, 1).with_p2p(peer).unwrap()));
        }

        // Repeating an address must not push out more than one new address does
        let mut repeated = vec![addr(49, 8); 8];
        repeated.push(addr(50, 1));
        update_addresses(&mut kademlia, peer, repeated);
        let kept = addresses(&mut kademlia);
        assert_eq!(kept.len(), MAX_ADDRESSES_PER_PEER);
        assert!(kept.contains(&addr(50, 1).with_p2p(peer).unwrap()));
    }

    #[test]
    fn only_addresses_we_can_reach_are_dialable() {
        let peer = PeerId::random();
        let dialable = |addr: &str| {
            let addr: Multiaddr = addr.parse().unwrap();
            is_dialable(&addr.with_p2p(peer).unwrap())
        };
        assert!(dialable("/ip4/192.0.2.1/tcp/1"));
        assert!(dialable("/ip6/2001:db8::1/tcp/1"));
        assert!(dialable("/dns4/example.com/tcp/1"));
        assert!(!dialable("/ip4/127.0.0.1/tcp/1"));
        assert!(!dialable("/ip4/0.0.0.0/tcp/1"));
        assert!(!dialable("/ip4/192.0.2.1/udp/1/quic-v1"));
        assert!(!dialable("/ip4/192.0.2.1/tcp/1/ws"));
        assert!(!dialable(&format!(
            "/ip4/192.0.2.1/tcp/1/p2p/{}/p2p-circuit",
            PeerId::random()
        )));
    }

    #[test]
    fn peers_can_be_entered_as_id_or_address() {
        let id = PeerId::random();
        let parsed = parse_peer(&id.to_string()).unwrap();
        assert_eq!(parsed.to_string(), format!("/p2p/{id}"));
        let addr = format!("/ip4/192.0.2.1/tcp/1/p2p/{id}");
        assert_eq!(parse_peer(&addr).unwrap().to_string(), addr);
        assert!(parse_peer("").is_err());
        assert!(parse_peer("192.0.2.1").is_err());
        assert!(parse_peer("/ip4/nonsense").is_err());
    }
}
