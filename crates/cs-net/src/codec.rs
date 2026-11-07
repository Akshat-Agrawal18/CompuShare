//! `request_response` codec over `cs-proto` framing.
//!
//! Each request and response is one `u32`-length-prefixed frame. The length
//! is checked against the message type's `MAX_FRAME` before any buffer is
//! allocated, and the payload must decode strictly (no trailing bytes).

use std::io;
use std::marker::PhantomData;

use cs_proto::frame::{FrameError, Message, read_frame, write_frame};
use futures::{AsyncRead, AsyncWrite, AsyncWriteExt};
use libp2p::StreamProtocol;
use libp2p::request_response::Codec;

/// Codec for one request type and one response type.
pub struct FramedCodec<Req, Resp> {
    _marker: PhantomData<fn() -> (Req, Resp)>,
}

impl<Req, Resp> std::fmt::Debug for FramedCodec<Req, Resp> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FramedCodec")
    }
}

impl<Req, Resp> Default for FramedCodec<Req, Resp> {
    fn default() -> Self {
        Self {
            _marker: PhantomData,
        }
    }
}

impl<Req, Resp> Clone for FramedCodec<Req, Resp> {
    fn clone(&self) -> Self {
        Self::default()
    }
}

fn to_io(e: FrameError) -> io::Error {
    match e {
        FrameError::Io(e) => e,
        FrameError::Closed => io::Error::from(io::ErrorKind::UnexpectedEof),
        other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
    }
}

async fn read_msg<M: Message, T: AsyncRead + Unpin + Send>(io: &mut T) -> io::Result<M> {
    let buf = read_frame(io, M::MAX_FRAME).await.map_err(to_io)?;
    M::from_bytes(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

async fn write_bytes<T: AsyncWrite + Unpin + Send>(
    io: &mut T,
    payload: Vec<u8>,
    max: usize,
) -> io::Result<()> {
    write_frame(io, &payload, max).await.map_err(to_io)?;
    io.close().await
}

impl<Req, Resp> Codec for FramedCodec<Req, Resp>
where
    Req: Message + Send + 'static,
    Resp: Message + Send + 'static,
{
    type Protocol = StreamProtocol;
    type Request = Req;
    type Response = Resp;

    async fn read_request<T>(&mut self, _: &StreamProtocol, io: &mut T) -> io::Result<Req>
    where
        T: AsyncRead + Unpin + Send,
    {
        read_msg(io).await
    }

    async fn read_response<T>(&mut self, _: &StreamProtocol, io: &mut T) -> io::Result<Resp>
    where
        T: AsyncRead + Unpin + Send,
    {
        read_msg(io).await
    }

    async fn write_request<T>(&mut self, _: &StreamProtocol, io: &mut T, req: Req) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        write_bytes(io, req.to_bytes(), Req::MAX_FRAME).await
    }

    async fn write_response<T>(
        &mut self,
        _: &StreamProtocol,
        io: &mut T,
        res: Resp,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        write_bytes(io, res.to_bytes(), Resp::MAX_FRAME).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cs_proto::SessionId;
    use cs_proto::session::{SessionRequest, SessionResponse};
    use futures::io::Cursor;

    type C = FramedCodec<SessionRequest, SessionResponse>;

    fn proto() -> StreamProtocol {
        StreamProtocol::new(cs_proto::session::PROTOCOL)
    }

    #[tokio::test]
    async fn round_trip() {
        let mut c = C::default();
        let m = SessionRequest::Close {
            session_id: SessionId([3; 16]),
        };
        let mut buf = Cursor::new(Vec::new());
        c.write_request(&proto(), &mut buf, m.clone())
            .await
            .unwrap();
        let mut rd = Cursor::new(buf.into_inner());
        assert_eq!(c.read_request(&proto(), &mut rd).await.unwrap(), m);
    }

    #[tokio::test]
    async fn oversize_frame_rejected_before_reading_body() {
        let mut c = C::default();
        let len = (cs_proto::session::MAX_SESSION_FRAME as u32 + 1).to_le_bytes();
        let mut rd = Cursor::new(len.to_vec());
        let e = c.read_request(&proto(), &mut rd).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn garbage_payload_rejected() {
        let mut c = C::default();
        let mut f = 3u32.to_le_bytes().to_vec();
        f.extend_from_slice(&[9, 9, 9]);
        let mut rd = Cursor::new(f);
        assert!(c.read_request(&proto(), &mut rd).await.is_err());
    }
}
