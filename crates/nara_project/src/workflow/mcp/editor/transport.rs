use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    path::Path,
    time::{Duration, Instant},
};

use nara_dev_protocol::editor_ipc::{EditorIpcEndpointRecord, EditorIpcTransport};

#[cfg(unix)]
mod unix;

pub(super) struct DeadlineStream {
    stream: Stream,
    deadline: Instant,
}

enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl DeadlineStream {
    pub(super) fn connect(
        directory: &Path,
        endpoint: &EditorIpcEndpointRecord,
        timeout: Duration,
    ) -> io::Result<Self> {
        let deadline = Instant::now() + timeout;
        #[cfg(windows)]
        let _ = directory;
        let stream = match &endpoint.transport {
            EditorIpcTransport::LoopbackTcp { port } if *port != 0 => {
                let address = SocketAddr::from((Ipv4Addr::LOCALHOST, *port));
                let stream = TcpStream::connect_timeout(&address, timeout)?;
                stream.set_nodelay(true)?;
                Stream::Tcp(stream)
            }
            #[cfg(unix)]
            EditorIpcTransport::UnixSocket { path } => {
                let expected = directory.join(format!("{}.sock", endpoint.owner_nonce));
                if expected.to_str() != Some(path.as_str()) {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                Stream::Unix(unix::connect(&expected, deadline)?)
            }
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        Ok(Self { stream, deadline })
    }

    pub(super) fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = deadline;
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let wait = deadline.saturating_duration_since(Instant::now());
    if wait.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(wait)
}

impl Read for DeadlineStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let wait = Some(remaining(self.deadline)?);
        match &mut self.stream {
            Stream::Tcp(stream) => {
                stream.set_read_timeout(wait)?;
                stream.read(buffer)
            }
            #[cfg(unix)]
            Stream::Unix(stream) => {
                stream.set_read_timeout(wait)?;
                stream.read(buffer)
            }
        }
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let wait = Some(remaining(self.deadline)?);
        match &mut self.stream {
            Stream::Tcp(stream) => {
                stream.set_write_timeout(wait)?;
                stream.write(buffer)
            }
            #[cfg(unix)]
            Stream::Unix(stream) => {
                stream.set_write_timeout(wait)?;
                stream.write(buffer)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
