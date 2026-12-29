//! The codec parses bytes sent by untrusted peers, so malformed frames must
//! produce an error rather than a panic or an attacker-sized allocation.

use cipherstream::file_transfer::files::ChunkHashes;
use cipherstream::protocol::{
    CHUNK_SIZE, ContentId, DATA_PROTOCOL, DataReply, DataRequest, MessageCodec, OFFER_PROTOCOL,
    Offer, OfferReply,
};
use futures::{executor::block_on, io::Cursor};
use libp2p::{StreamProtocol, request_response::Codec};
use std::io;

const OFFERS: StreamProtocol = StreamProtocol::new(OFFER_PROTOCOL);
const DATA: StreamProtocol = StreamProtocol::new(DATA_PROTOCOL);

type OfferCodec = MessageCodec<Offer, OfferReply>;
type DataCodec = MessageCodec<DataRequest, DataReply>;

fn frame(body: &[u8]) -> Vec<u8> {
    let mut frame = (body.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(body);
    frame
}

fn read_offer(bytes: &[u8]) -> io::Result<Offer> {
    block_on(OfferCodec::default().read_request(&OFFERS, &mut Cursor::new(bytes)))
}

fn write_offer(request: Offer) -> io::Result<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    block_on(OfferCodec::default().write_request(&OFFERS, &mut out, request))?;
    Ok(out.into_inner())
}

fn read_data(bytes: &[u8]) -> io::Result<DataReply> {
    block_on(DataCodec::default().read_response(&DATA, &mut Cursor::new(bytes)))
}

fn write_data(reply: DataReply) -> io::Result<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    block_on(DataCodec::default().write_response(&DATA, &mut out, reply))?;
    Ok(out.into_inner())
}

fn some_file() -> ContentId {
    ChunkHashes::from_pages(0, &[]).unwrap().id()
}

fn offer(name: String) -> Offer {
    Offer {
        id: u128::MAX,
        file: some_file(),
        name,
        size: 1024,
    }
}

#[test]
fn messages_are_read_as_they_were_written() {
    let request = offer("ünï cödé.txt".into());
    let bytes = write_offer(request.clone()).unwrap();
    assert_eq!(read_offer(&bytes).unwrap(), request);

    let mut codec = OfferCodec::default();
    for reply in [
        OfferReply::Received,
        OfferReply::Refused("no".into()),
        OfferReply::Interrupted,
    ] {
        let mut out = Cursor::new(Vec::new());
        block_on(codec.write_response(&OFFERS, &mut out, reply.clone())).unwrap();
        out.set_position(0);
        let read = block_on(codec.read_response(&OFFERS, &mut out)).unwrap();
        assert_eq!(read, reply);
    }

    let mut codec = DataCodec::default();
    for request in [
        DataRequest::Hashes {
            file: some_file(),
            page: 3,
        },
        DataRequest::Chunk {
            file: some_file(),
            index: u32::MAX,
            received: u64::MAX,
        },
        DataRequest::Withdraw(u128::MAX),
        DataRequest::Folder("ünï cödé".into()),
    ] {
        let mut out = Cursor::new(Vec::new());
        block_on(codec.write_request(&DATA, &mut out, request.clone())).unwrap();
        out.set_position(0);
        let read = block_on(codec.read_request(&DATA, &mut out)).unwrap();
        assert_eq!(read, request);
    }

    // The largest chunk has to fit
    let chunk = (0..CHUNK_SIZE).map(|i| i as u8).collect();
    for reply in [
        DataReply::Data(chunk),
        DataReply::NotOffered,
        DataReply::Refused("no".into()),
        DataReply::Withdrawn,
        DataReply::Folder {
            listing: some_file(),
            size: u64::MAX,
        },
    ] {
        let bytes = write_data(reply.clone()).unwrap();
        assert_eq!(read_data(&bytes).unwrap(), reply);
    }
}

#[test]
fn data_claiming_a_huge_length_is_rejected() {
    // Data, then a near-u64::MAX length
    let mut body = vec![0];
    body.extend_from_slice(&[0xff; 7]);
    body.push(0x7f);
    assert!(read_data(&frame(&body)).is_err());
}

#[test]
fn oversized_frames_are_rejected_before_reading_them() {
    let length = u32::MAX.to_be_bytes();
    let error = read_data(&length).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    // Only replies with data may be that large
    let length = (CHUNK_SIZE as u32).to_be_bytes();
    let error = read_offer(&length).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn incomplete_and_trailing_bytes_are_rejected() {
    let bytes = write_offer(offer("a.txt".into())).unwrap();
    let body = &bytes[4..];
    assert!(read_offer(&frame(body)).is_ok());
    assert!(read_offer(&frame(&body[..body.len() - 1])).is_err());
    assert!(read_offer(&frame(&[body, &[0]].concat())).is_err());
    assert!(read_offer(&bytes[..bytes.len() - 1]).is_err());
    assert!(read_offer(&frame(&[9])).is_err());
}

#[test]
fn sending_what_the_receiver_would_reject_fails() {
    assert!(write_offer(offer("x".repeat(64 * 1024))).is_err());
    assert!(write_data(DataReply::Data(vec![0; 2 * CHUNK_SIZE])).is_err());
}
