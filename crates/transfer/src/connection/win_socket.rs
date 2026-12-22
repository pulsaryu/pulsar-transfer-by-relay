use std::{
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, ready},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};

// native-tls returns one error type for Schannel failures and TCP failures.
// Observe the underlying socket so the receiver can report the right state.
pub(crate) struct Transport {
    socket: TcpStream,
    interrupted: Arc<AtomicBool>,
}

impl Transport {
    pub(crate) fn observe(socket: TcpStream) -> (Self, Arc<AtomicBool>) {
        let interrupted = Arc::new(AtomicBool::new(false));
        (
            Self {
                socket,
                interrupted: interrupted.clone(),
            },
            interrupted,
        )
    }
}

impl AsyncRead for Transport {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let remaining = buffer.remaining();
        let result = ready!(Pin::new(&mut self.socket).poll_read(cx, buffer));
        if result.is_err() || (remaining != 0 && buffer.remaining() == remaining) {
            self.interrupted.store(true, Ordering::Relaxed);
        }
        Poll::Ready(result)
    }
}

impl AsyncWrite for Transport {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = ready!(Pin::new(&mut self.socket).poll_write(cx, data));
        if result.is_err() || (!data.is_empty() && matches!(result, Ok(0))) {
            self.interrupted.store(true, Ordering::Relaxed);
        }
        Poll::Ready(result)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}
