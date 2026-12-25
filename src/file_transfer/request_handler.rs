use super::types::{ProtocolRequest, ProtocolResponse};
use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use libp2p::request_response::Codec;
use serde::{Serialize, de::DeserializeOwned};
use std::io;

/// Protocol identifier for file transfer
#[derive(Debug, Clone, Default)]
pub struct FileTransferProtocol;

impl FileTransferProtocol {
    pub fn new() -> Self {
        Self
    }
}

impl AsRef<str> for FileTransferProtocol {
    fn as_ref(&self) -> &str {
        "/cipherstream/file-transfer/1.0.0"
    }
}

/// Codec for encoding/decoding file transfer messages.
///
/// Each message is a big-endian `u32` length followed by a postcard payload.
#[derive(Default, Debug, Clone)]
pub struct FileTransferCodec;

// To protect against unbounded memory allocation, limit the maximum frame size.
// The project targets ~1MB chunks, so a 2MB cap provides headroom.
const MAX_FRAME_SIZE: usize = 2 * 1024 * 1024; // 2 MiB
// Only file chunks carry bulk data; every other message must stay small.
const MAX_CONTROL_SIZE: usize = 64 * 1024; // 64 KiB
// Responses repeat the transfer ID, so it must leave room for the rest of them.
// Our own IDs are UUIDs, which take 36 bytes.
const MAX_TRANSFER_ID_SIZE: usize = 64;

/// Check what the frame size alone does not tell, returning the size limit
/// for this kind of request.
fn check_request(request: &ProtocolRequest) -> io::Result<usize> {
    let id_len = request.transfer_id().len();
    if id_len > MAX_TRANSFER_ID_SIZE {
        return Err(invalid_data(format!(
            "transfer ID too long: {id_len} > {MAX_TRANSFER_ID_SIZE}"
        )));
    }
    Ok(match request {
        ProtocolRequest::FileChunk { .. } => MAX_FRAME_SIZE,
        _ => MAX_CONTROL_SIZE,
    })
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn check_size(len: usize, limit: usize) -> io::Result<()> {
    if len > limit {
        return Err(invalid_data(format!("frame too large: {len} > {limit}")));
    }
    Ok(())
}

/// Read one length-prefixed message, returning it with its encoded size.
async fn read_frame<T, M>(io: &mut T, limit: usize) -> io::Result<(M, usize)>
where
    T: AsyncRead + Unpin + Send,
    M: DeserializeOwned,
{
    let mut len_bytes = [0u8; 4];
    io.read_exact(&mut len_bytes).await?;
    let len = u32::from_be_bytes(len_bytes) as usize;
    check_size(len, limit)?;

    let mut buffer = vec![0u8; len];
    io.read_exact(&mut buffer).await?;

    let (message, rest) = postcard::take_from_bytes(&buffer).map_err(invalid_data)?;
    if !rest.is_empty() {
        return Err(invalid_data(format!("{} trailing bytes", rest.len())));
    }
    Ok((message, len))
}

/// Write one length-prefixed message, refusing frames the receiver would reject.
async fn write_frame<T, M>(io: &mut T, message: &M, limit: usize) -> io::Result<()>
where
    T: AsyncWrite + Unpin + Send,
    M: Serialize + Sync,
{
    let data = postcard::to_stdvec(message).map_err(invalid_data)?;
    check_size(data.len(), limit)?;

    io.write_all(&(data.len() as u32).to_be_bytes()).await?;
    io.write_all(&data).await?;
    io.flush().await
}

impl Codec for FileTransferCodec {
    type Protocol = FileTransferProtocol;
    type Request = ProtocolRequest;
    type Response = ProtocolResponse;

    async fn read_request<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        let (request, len) = read_frame(io, MAX_FRAME_SIZE).await?;
        // The kind of request is only known once it is decoded
        check_size(len, check_request(&request)?)?;
        Ok(request)
    }

    async fn read_response<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        Ok(read_frame(io, MAX_CONTROL_SIZE).await?.0)
    }

    async fn write_request<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
        req: Self::Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        write_frame(io, &req, check_request(&req)?).await
    }

    async fn write_response<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
        res: Self::Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        write_frame(io, &res, MAX_CONTROL_SIZE).await
    }
}
