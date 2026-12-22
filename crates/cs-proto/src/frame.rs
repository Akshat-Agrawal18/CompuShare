//! Length-prefixed framing for libp2p streams.
//!
//! Every message is sent as `u32 len` (little-endian) followed by `len`
//! bytes of payload. `len` must be `1..=M::MAX_FRAME` for the message type
//! `M`; the limit is checked *before* any buffer is allocated. The payload
//! must decode to exactly one message with no trailing bytes.

use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::wire::{Decode, Encode, WireError};

/// A framed protocol message with a per-type size limit.
pub trait Message: Encode + Decode {
    /// Largest accepted payload, in bytes.
    const MAX_FRAME: usize;
}

/// Framing or decoding failure.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// The underlying stream failed (including EOF mid-frame).
    #[error("stream I/O: {0}")]
    Io(#[from] std::io::Error),
    /// The stream ended cleanly before a new frame began.
    #[error("stream closed")]
    Closed,
    /// The declared length is zero or above the limit.
    #[error("frame length {len} not in 1..={max}")]
    BadLength {
        /// Declared length.
        len: u64,
        /// Limit for this message type.
        max: usize,
    },
    /// The payload did not decode.
    #[error("decode: {0}")]
    Decode(#[from] WireError),
}

/// Encode a message into a complete frame (prefix + payload).
pub fn encode_frame<M: Message>(m: &M) -> Result<Vec<u8>, FrameError> {
    let payload = m.to_bytes();
    check_len(payload.len() as u64, M::MAX_FRAME)?;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decode a complete frame held in memory. Rejects trailing bytes.
pub fn decode_frame<M: Message>(frame: &[u8]) -> Result<M, FrameError> {
    let (prefix, rest) = frame.split_first_chunk::<4>().ok_or(WireError::Truncated {
        needed: 4,
        available: frame.len(),
    })?;
    let len = u32::from_le_bytes(*prefix);
    check_len(u64::from(len), M::MAX_FRAME)?;
    if rest.len() != len as usize {
        return Err(FrameError::BadLength {
            len: rest.len() as u64,
            max: len as usize,
        });
    }
    Ok(M::from_bytes(rest)?)
}

fn check_len(len: u64, max: usize) -> Result<(), FrameError> {
    if len == 0 || len > max as u64 {
        Err(FrameError::BadLength { len, max })
    } else {
        Ok(())
    }
}

/// Most bytes reserved for a frame before any of its payload has arrived.
const READ_CHUNK: usize = 64 * 1024;

/// Read one raw frame payload of at most `max` bytes.
pub async fn read_frame<R: AsyncRead + Unpin>(
    r: &mut R,
    max: usize,
) -> Result<Vec<u8>, FrameError> {
    let mut prefix = [0u8; 4];
    // Distinguish clean close (no bytes) from truncation.
    let mut got = 0;
    while got < 4 {
        let n = r.read(&mut prefix[got..]).await?;
        if n == 0 {
            return if got == 0 {
                Err(FrameError::Closed)
            } else {
                Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into())
            };
        }
        got += n;
    }
    let len = u32::from_le_bytes(prefix);
    check_len(u64::from(len), max)?;
    // Grow with the bytes received, so a bare prefix cannot make us commit
    // the whole declared length.
    let mut buf = Vec::with_capacity((len as usize).min(READ_CHUNK));
    r.take(u64::from(len)).read_to_end(&mut buf).await?;
    if buf.len() != len as usize {
        return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
    }
    Ok(buf)
}

/// Write one raw frame payload, refusing payloads above `max`.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    payload: &[u8],
    max: usize,
) -> Result<(), FrameError> {
    check_len(payload.len() as u64, max)?;
    w.write_all(&(payload.len() as u32).to_le_bytes()).await?;
    w.write_all(payload).await?;
    w.flush().await?;
    Ok(())
}

/// Read and strictly decode one message.
pub async fn read_message<M: Message, R: AsyncRead + Unpin>(r: &mut R) -> Result<M, FrameError> {
    let buf = read_frame(r, M::MAX_FRAME).await?;
    Ok(M::from_bytes(&buf)?)
}

/// Encode and write one message.
pub async fn write_message<M: Message, W: AsyncWrite + Unpin>(
    w: &mut W,
    m: &M,
) -> Result<(), FrameError> {
    write_frame(w, &m.to_bytes(), M::MAX_FRAME).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionRequest;
    use crate::types::SessionId;
    use futures::executor::block_on;
    use futures::io::Cursor;

    #[test]
    fn async_round_trip() {
        let m = SessionRequest::Close {
            session_id: SessionId([4; 16]),
        };
        let mut buf = Cursor::new(Vec::new());
        block_on(write_message(&mut buf, &m)).unwrap();
        block_on(write_message(&mut buf, &m)).unwrap();
        let bytes = buf.into_inner();
        assert_eq!(
            decode_frame::<SessionRequest>(&encode_frame(&m).unwrap()).unwrap(),
            m
        );
        let mut rd = Cursor::new(bytes);
        assert_eq!(
            block_on(read_message::<SessionRequest, _>(&mut rd)).unwrap(),
            m
        );
        assert_eq!(
            block_on(read_message::<SessionRequest, _>(&mut rd)).unwrap(),
            m
        );
        assert!(matches!(
            block_on(read_message::<SessionRequest, _>(&mut rd)),
            Err(FrameError::Closed)
        ));
    }

    #[test]
    fn oversize_prefix_rejected_before_allocation() {
        let mut rd = Cursor::new(u32::MAX.to_le_bytes().to_vec());
        assert!(matches!(
            block_on(read_message::<SessionRequest, _>(&mut rd)),
            Err(FrameError::BadLength { .. })
        ));
    }

    #[test]
    fn zero_length_rejected() {
        let mut rd = Cursor::new(0u32.to_le_bytes().to_vec());
        assert!(matches!(
            block_on(read_frame(&mut rd, 10)),
            Err(FrameError::BadLength { .. })
        ));
    }

    #[test]
    fn declared_length_is_not_allocated_up_front() {
        struct Probe(Cursor<Vec<u8>>, usize);
        impl AsyncRead for Probe {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
                buf: &mut [u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                self.1 = self.1.max(buf.len());
                std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
            }
        }
        let max = 64 * 1024 * 1024;
        let mut rd = Probe(Cursor::new((max as u32).to_le_bytes().to_vec()), 0);
        assert!(matches!(
            block_on(read_frame(&mut rd, max)),
            Err(FrameError::Io(_))
        ));
        assert!(rd.1 <= READ_CHUNK);
    }

    #[test]
    fn truncated_prefix_is_io_error() {
        let mut rd = Cursor::new(vec![1, 0]);
        assert!(matches!(
            block_on(read_frame(&mut rd, 10)),
            Err(FrameError::Io(_))
        ));
    }

    #[test]
    fn trailing_bytes_in_payload_rejected() {
        let m = SessionRequest::Close {
            session_id: SessionId([4; 16]),
        };
        let mut p = m.to_bytes();
        p.push(0);
        let mut f = (p.len() as u32).to_le_bytes().to_vec();
        f.extend_from_slice(&p);
        assert!(matches!(
            decode_frame::<SessionRequest>(&f),
            Err(FrameError::Decode(WireError::TrailingBytes(1)))
        ));
    }
}
