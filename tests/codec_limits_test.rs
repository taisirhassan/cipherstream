//! The codec parses bytes sent by untrusted peers, so malformed frames must
//! produce an error rather than a panic or an attacker-sized allocation.

use cipherstream::file_transfer::{FileTransferCodec, FileTransferProtocol, ProtocolRequest};
use futures::{executor::block_on, io::Cursor};
use libp2p::request_response::Codec;

fn frame(body: &[u8]) -> Vec<u8> {
    let mut frame = (body.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(body);
    frame
}

fn read(bytes: Vec<u8>) -> std::io::Result<ProtocolRequest> {
    block_on(FileTransferCodec.read_request(&FileTransferProtocol, &mut Cursor::new(bytes)))
}

#[test]
fn chunk_claiming_a_huge_data_length_is_rejected() {
    // FileChunk, empty transfer_id, chunk 0 of 0, then a near-u64::MAX data length.
    let mut body = vec![1, 0, 0, 0, 253];
    body.extend_from_slice(&[0xff; 7]);
    body.push(0x7f);
    assert!(read(frame(&body)).is_err());
}

#[test]
fn oversized_frame_is_rejected_before_reading_it() {
    let error = read(u32::MAX.to_be_bytes().to_vec()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn trailing_bytes_are_rejected() {
    // CancelTransfer with an empty transfer_id, then one stray byte.
    assert!(read(frame(&[2, 0])).is_ok());
    assert!(read(frame(&[2, 0, 0])).is_err());
}

/// Checks that `request` can be neither received nor sent
fn assert_rejected(request: ProtocolRequest) {
    let body = postcard::to_stdvec(&request).unwrap();
    assert!(read(frame(&body)).is_err());

    let mut out = Cursor::new(Vec::new());
    assert!(
        block_on(FileTransferCodec.write_request(&FileTransferProtocol, &mut out, request))
            .is_err()
    );
    assert!(out.into_inner().is_empty());
}

#[test]
fn bulk_data_is_only_allowed_in_chunks() {
    assert_rejected(ProtocolRequest::HandshakeRequest {
        filename: "x".repeat(65 * 1024),
        filesize: 1,
        transfer_id: "t1".into(),
    });
}

#[test]
fn transfer_ids_too_long_to_repeat_in_a_response_are_rejected() {
    let transfer_id = "x".repeat(65);
    assert_rejected(ProtocolRequest::HandshakeRequest {
        filename: "a.txt".into(),
        filesize: 1,
        transfer_id: transfer_id.clone(),
    });
    assert_rejected(ProtocolRequest::FileChunk {
        transfer_id: transfer_id.clone(),
        chunk_index: 0,
        total_chunks: 1,
        data: vec![],
        is_last: true,
    });
    assert_rejected(ProtocolRequest::CancelTransfer { transfer_id });
}

#[test]
fn sending_a_frame_the_receiver_would_reject_fails() {
    let mut out = Cursor::new(Vec::new());
    let request = ProtocolRequest::FileChunk {
        transfer_id: String::new(),
        chunk_index: 0,
        total_chunks: 1,
        data: vec![0; 2 * 1024 * 1024],
        is_last: true,
    };
    assert!(
        block_on(FileTransferCodec.write_request(&FileTransferProtocol, &mut out, request))
            .is_err()
    );
    assert!(out.into_inner().is_empty());
}
