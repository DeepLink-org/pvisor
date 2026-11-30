//! Advance the startup handshake without blocking supervision of the runner.

use pvisor_guest::api::{GuestFrameWrite, MAX_FRAME, Reply, Request};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::runtime::{Builder, Runtime};
use tokio::time;

#[cfg(target_os = "linux")]
mod watch;
#[cfg(target_os = "linux")]
pub(super) use watch::ReadyWatch;

pub(super) const OWNER_CHECK_INTERVAL: Duration = Duration::from_millis(20);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct Probe {
    pending: Pin<Box<dyn Future<Output = ()>>>,
    runtime: Runtime,
}

impl Probe {
    pub(super) fn new(endpoint: PathBuf) -> io::Result<Self> {
        Ok(Self {
            pending: Box::pin(wait(endpoint)),
            runtime: Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()?,
        })
    }

    /// Give the same request another window to progress before the owner checks
    /// for runner exit or a stop. Dropping the probe closes any pending stream.
    pub(super) fn wait_for_ready(&mut self) -> bool {
        self.runtime.block_on(async {
            time::timeout(OWNER_CHECK_INTERVAL, self.pending.as_mut())
                .await
                .is_ok()
        })
    }
}

async fn wait(endpoint: PathBuf) {
    loop {
        if matches!(
            time::timeout(PROBE_TIMEOUT, ping(&endpoint)).await,
            Ok(Ok(Reply::Ready))
        ) {
            return;
        }
        time::sleep(OWNER_CHECK_INTERVAL).await;
    }
}

async fn ping(endpoint: &Path) -> io::Result<Reply> {
    let mut stream = UnixStream::connect(endpoint).await?;
    let mut request = Vec::new();
    request.write_frame(&Request::Ping {})?;
    stream.write_all(&request).await?;

    let len = stream.read_u32().await? as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "guest control frame exceeds 1 MiB",
        ));
    }
    let mut frame = vec![0; len];
    stream.read_exact(&mut frame).await?;
    Ok(serde_json::from_slice(&frame)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pvisor_guest::api::GuestFrameRead;
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    fn start() -> (tempfile::TempDir, Probe, UnixStream) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("control.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut probe = Probe::new(path).unwrap();
        assert!(!probe.wait_for_ready());
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        assert!(matches!(
            stream.read_frame::<Request>().unwrap(),
            Request::Ping {}
        ));
        (root, probe, stream)
    }

    #[test]
    fn probe_preserves_partial_frame_between_owner_checks() {
        let (_root, mut probe, mut stream) = start();
        let mut reply = Vec::new();
        reply.write_frame(&Reply::Ready).unwrap();
        stream.write_all(&reply[..2]).unwrap();
        assert!(!probe.wait_for_ready());
        stream.write_all(&reply[2..5]).unwrap();
        assert!(!probe.wait_for_ready());
        stream.write_all(&reply[5..]).unwrap();
        assert!(probe.wait_for_ready());
    }

    #[test]
    fn dropping_probe_closes_stalled_handshake() {
        let (_root, probe, mut stream) = start();
        drop(probe);
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    }

    #[tokio::test]
    async fn timed_out_partial_reply_is_closed_and_retried() {
        async fn read_ping(stream: &mut tokio::net::UnixStream) {
            let size = stream.read_u32().await.unwrap() as usize;
            assert!(size <= MAX_FRAME);
            let mut raw = vec![0; size];
            stream.read_exact(&mut raw).await.unwrap();
            assert!(matches!(
                serde_json::from_slice::<Request>(&raw).unwrap(),
                Request::Ping {}
            ));
        }

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let probe = tokio::spawn(wait(path));
        let (mut first, _) = listener.accept().await.unwrap();
        read_ping(&mut first).await;
        first.write_all(&[0, 0]).await.unwrap();

        time::pause();
        time::advance(PROBE_TIMEOUT + Duration::from_millis(1)).await;
        let mut one = [0u8];
        assert_eq!(
            time::timeout(Duration::from_secs(1), first.read(&mut one))
                .await
                .unwrap()
                .unwrap(),
            0
        );

        let (mut next, _) = time::timeout(Duration::from_secs(1), listener.accept())
            .await
            .unwrap()
            .unwrap();
        read_ping(&mut next).await;
        let mut reply = Vec::new();
        reply.write_frame(&Reply::Ready).unwrap();
        next.write_all(&reply).await.unwrap();
        time::timeout(Duration::from_secs(1), probe)
            .await
            .unwrap()
            .unwrap();
    }
}
