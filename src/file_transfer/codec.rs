use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use libp2p::{StreamProtocol, request_response::Codec};
use serde::{Serialize, de::DeserializeOwned};
use std::io;
use std::marker::PhantomData;

/// Something that peers send to each other
pub trait Message: Serialize + DeserializeOwned + Send + Sync + 'static {
    /// How large a peer may make it, so that it cannot fill up our memory
    const MAX_SIZE: usize;
}

/// Encodes the messages of one protocol.
///
/// Each message is a big-endian `u32` length followed by a postcard payload.
pub struct MessageCodec<Request, Response>(PhantomData<fn() -> (Request, Response)>);

// Derived, these would require the same of the messages
impl<Request, Response> Default for MessageCodec<Request, Response> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

impl<Request, Response> Clone for MessageCodec<Request, Response> {
    fn clone(&self) -> Self {
        Self::default()
    }
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn check_size<M: Message>(len: usize) -> io::Result<()> {
    if len > M::MAX_SIZE {
        let error = format!("message too large: {len} > {}", M::MAX_SIZE);
        return Err(invalid_data(error));
    }
    Ok(())
}

async fn read<M: Message>(io: &mut (impl AsyncRead + Unpin + Send)) -> io::Result<M> {
    let mut len_bytes = [0u8; 4];
    io.read_exact(&mut len_bytes).await?;
    let len = u32::from_be_bytes(len_bytes) as usize;
    check_size::<M>(len)?;

    let mut buffer = vec![0u8; len];
    io.read_exact(&mut buffer).await?;

    let (message, rest) = postcard::take_from_bytes(&buffer).map_err(invalid_data)?;
    if !rest.is_empty() {
        return Err(invalid_data(format!("{} trailing bytes", rest.len())));
    }
    Ok(message)
}

/// Fails if the receiver would reject the message
async fn write<M: Message>(
    io: &mut (impl AsyncWrite + Unpin + Send),
    message: &M,
) -> io::Result<()> {
    let data = postcard::to_stdvec(message).map_err(invalid_data)?;
    check_size::<M>(data.len())?;

    io.write_all(&(data.len() as u32).to_be_bytes()).await?;
    io.write_all(&data).await?;
    io.flush().await
}

impl<Request: Message, Response: Message> Codec for MessageCodec<Request, Response> {
    type Protocol = StreamProtocol;
    type Request = Request;
    type Response = Response;

    async fn read_request<T>(&mut self, _: &StreamProtocol, io: &mut T) -> io::Result<Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        read(io).await
    }

    async fn read_response<T>(&mut self, _: &StreamProtocol, io: &mut T) -> io::Result<Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        read(io).await
    }

    async fn write_request<T>(
        &mut self,
        _: &StreamProtocol,
        io: &mut T,
        request: Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        write(io, &request).await
    }

    async fn write_response<T>(
        &mut self,
        _: &StreamProtocol,
        io: &mut T,
        response: Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        write(io, &response).await
    }
}
