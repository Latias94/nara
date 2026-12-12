use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

use nara_dev_protocol::editor_ipc::{
    EditorIpcEndpointRecord, EditorIpcErrorCode, EditorIpcTransport,
};

#[cfg(unix)]
use super::native::{self, SocketFile};
use super::{EditorIpcError, frame, io_error, native::PrivateDirectory};

pub(super) enum Listener {
    #[cfg(unix)]
    Unix {
        listener: UnixListener,
        _socket: SocketFile,
    },
    Tcp(TcpListener),
}

impl Listener {
    pub(super) fn bind(
        directory: &PrivateDirectory,
        owner_nonce: &str,
    ) -> io::Result<(Self, EditorIpcTransport)> {
        #[cfg(unix)]
        {
            let path = directory.socket_path(owner_nonce);
            if native::socket_path_fits(&path)
                && let Some(path) = path.to_str()
            {
                let (listener, socket) = directory.bind_socket(owner_nonce)?;
                return Ok((
                    Self::Unix {
                        listener,
                        _socket: socket,
                    },
                    EditorIpcTransport::UnixSocket {
                        path: path.to_owned(),
                    },
                ));
            }
            // Native socket addresses have a small, fixed path limit. Long and non-UTF-8 paths
            // use the same authenticated IPv4 loopback path as Windows.
        }
        #[cfg(windows)]
        let _ = (directory, owner_nonce);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let transport = EditorIpcTransport::LoopbackTcp {
            port: listener.local_addr()?.port(),
        };
        Ok((Self::Tcp(listener), transport))
    }

    pub(super) fn accept(&self) -> io::Result<Stream> {
        match self {
            #[cfg(unix)]
            Self::Unix { listener, .. } => {
                let (stream, _) = listener.accept()?;
                stream.set_nonblocking(true)?;
                native::verify_peer(&stream)?;
                Ok(Stream::Unix(stream))
            }
            Self::Tcp(listener) => {
                let (stream, address) = listener.accept()?;
                if !address.ip().is_loopback() {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                stream.set_nonblocking(true)?;
                stream.set_nodelay(true)?;
                Ok(Stream::Tcp(stream))
            }
        }
    }
}

pub(super) enum Stream {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Stream {
    pub(super) fn connect(
        directory: &PrivateDirectory,
        endpoint: &EditorIpcEndpointRecord,
        deadline: Instant,
    ) -> Result<Self, EditorIpcError> {
        #[cfg(windows)]
        let _ = directory;
        match &endpoint.transport {
            #[cfg(unix)]
            EditorIpcTransport::UnixSocket { path } => {
                let expected = directory.socket_path(&endpoint.owner_nonce);
                if expected.to_str() != Some(path.as_str()) {
                    return Err(EditorIpcError::new(
                        EditorIpcErrorCode::AuthFailed,
                        "control socket path does not match the private endpoint",
                    ));
                }
                frame::remaining(deadline)?;
                native::connect_socket(&expected, deadline)
                    .map(Self::Unix)
                    .map_err(|error| connect_error("connect to control socket", error))
            }
            EditorIpcTransport::LoopbackTcp { port } if *port != 0 => {
                let address = SocketAddr::from((Ipv4Addr::LOCALHOST, *port));
                let stream = TcpStream::connect_timeout(&address, frame::remaining(deadline)?)
                    .map_err(|error| connect_error("connect to control listener", error))?;
                stream
                    .set_nodelay(true)
                    .map_err(|error| io_error("configure control socket", error))?;
                Ok(Self::Tcp(stream))
            }
            _ => Err(EditorIpcError::new(
                EditorIpcErrorCode::InvalidRequest,
                "invalid native control endpoint transport",
            )),
        }
    }

    pub(super) fn set_read_timeout(&self, timeout: Duration) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.set_read_timeout(Some(timeout)),
            Self::Tcp(stream) => stream.set_read_timeout(Some(timeout)),
        }
    }

    pub(super) fn set_write_timeout(&self, timeout: Duration) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.set_write_timeout(Some(timeout)),
            Self::Tcp(stream) => stream.set_write_timeout(Some(timeout)),
        }
    }
}

fn connect_error(action: &str, error: io::Error) -> EditorIpcError {
    let code = match error.kind() {
        io::ErrorKind::PermissionDenied => EditorIpcErrorCode::AuthFailed,
        io::ErrorKind::InvalidInput => EditorIpcErrorCode::InvalidRequest,
        _ => EditorIpcErrorCode::NotFound,
    };
    io_error(action, error).with_code(code)
}

impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.read(buffer),
            Self::Tcp(stream) => stream.read(buffer),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.write(buffer),
            Self::Tcp(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
