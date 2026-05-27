//! Per-workspace remote proxy: connects the local server to a remote herdr
//! server over SSH so individual workspaces can run on a remote host.
//!
//! The local server holds a `RemoteWorkspaceProxy` for each connected remote
//! host. When a remote workspace is focused the server routes client input
//! through the proxy and forwards rendered frames from the proxy back to
//! local clients.

use std::io::{self, Write as _};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::events::AppEvent;
use crate::protocol::{
    self, ClientKeybindings, ClientMessage, RenderEncoding, ServerMessage,
    MAX_FRAME_SIZE, PROTOCOL_VERSION,
};
use crate::remote::{
    check_remote_herdr_available, proxy_socket_path, SshStdioBridge,
};

const PROXY_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const PROXY_CONNECT_RETRY: Duration = Duration::from_millis(100);
const PROXY_CONNECT_DEADLINE: Duration = Duration::from_secs(10);

/// Newtype wrapper so `RemoteWorkspaceProxy` can travel through the `AppEvent` channel.
pub(crate) struct RemoteProxyBox(pub(crate) RemoteWorkspaceProxy);

impl std::fmt::Debug for RemoteProxyBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RemoteProxyBox({})", self.0.host)
    }
}

/// A live connection from the local server to a remote herdr server.
///
/// Dropping this value closes the SSH bridge and stops the reader thread.
pub(crate) struct RemoteWorkspaceProxy {
    pub(crate) host: String,
    input_tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    _bridge: SshStdioBridge,
}

impl RemoteWorkspaceProxy {
    /// Connect to `host` and authenticate with the remote herdr server.
    ///
    /// `cols`/`rows` are the current terminal dimensions; `event_tx` receives
    /// `AppEvent::RemoteFrame` and `AppEvent::RemoteProxyDisconnected` events.
    pub(crate) fn connect(
        host: String,
        session_name: String,
        cols: u16,
        rows: u16,
        event_tx: mpsc::Sender<AppEvent>,
    ) -> io::Result<Self> {
        let remote_herdr = check_remote_herdr_available(&host)?;
        let socket_path = proxy_socket_path(&host, &session_name);

        let bridge = SshStdioBridge::start(
            host.clone(),
            remote_herdr,
            socket_path.clone(),
            session_name,
        )?;

        // The bridge socket is ready; connect with retries while the SSH
        // process starts and the remote server comes up.
        let deadline = Instant::now() + PROXY_CONNECT_DEADLINE;
        let stream = loop {
            match UnixStream::connect(&socket_path) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(PROXY_CONNECT_RETRY);
                }
                Err(e) => {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("timed out connecting to remote proxy bridge: {e}"),
                    ));
                }
            }
        };

        // Perform the herdr client handshake.
        let stream = do_handshake(stream, cols, rows)?;

        // Clone the stream: writer thread owns one end, reader thread owns the other.
        let write_stream = stream.try_clone()?;

        let (input_tx, input_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(64);

        let writer_host = host.clone();
        std::thread::spawn(move || writer_thread(write_stream, input_rx, writer_host));

        let reader_host = host.clone();
        std::thread::spawn(move || reader_thread(stream, reader_host, event_tx));

        info!(%host, "remote workspace proxy connected");
        Ok(Self {
            host,
            input_tx,
            _bridge: bridge,
        })
    }

    /// Forward raw terminal input bytes to the remote server.
    pub(crate) fn send_input(&self, data: &[u8]) {
        if let Ok(bytes) = serialize_message(&ClientMessage::Input {
            data: data.to_vec(),
        }) {
            let _ = self.input_tx.try_send(bytes);
        }
    }

    /// Notify the remote server of a terminal resize.
    pub(crate) fn send_resize(&self, cols: u16, rows: u16) {
        if let Ok(bytes) = serialize_message(&ClientMessage::Resize {
            cols,
            rows,
            cell_width_px: 0,
            cell_height_px: 0,
        }) {
            let _ = self.input_tx.try_send(bytes);
        }
    }
}

// ---------------------------------------------------------------------------
// Handshake
// ---------------------------------------------------------------------------

fn do_handshake(mut stream: UnixStream, cols: u16, rows: u16) -> io::Result<UnixStream> {
    let hello = ClientMessage::Hello {
        version: PROTOCOL_VERSION,
        cols,
        rows,
        cell_width_px: 0,
        cell_height_px: 0,
        requested_encoding: RenderEncoding::SemanticFrame,
        keybindings: ClientKeybindings::Server,
    };

    protocol::write_message(&mut stream, &hello)
        .map_err(|e| io::Error::other(format!("proxy handshake send failed: {e}")))?;

    stream.set_read_timeout(Some(PROXY_HANDSHAKE_TIMEOUT))?;
    let welcome: ServerMessage =
        protocol::read_message(&mut stream, MAX_FRAME_SIZE).map_err(|e| {
            io::Error::other(format!(
                "proxy handshake read failed (remote server may not be ready): {e}"
            ))
        })?;
    stream.set_read_timeout(None)?;

    match welcome {
        ServerMessage::Welcome {
            error: Some(msg), ..
        } => Err(io::Error::other(format!(
            "remote server rejected proxy connection: {msg}"
        ))),
        ServerMessage::Welcome { .. } => Ok(stream),
        _ => Err(io::Error::other(
            "unexpected message during remote proxy handshake",
        )),
    }
}

// ---------------------------------------------------------------------------
// Writer thread
// ---------------------------------------------------------------------------

fn writer_thread(
    mut stream: UnixStream,
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    host: String,
) {
    for msg_bytes in rx {
        // Write a length-prefixed frame.
        if stream.write_all(&msg_bytes).is_err() {
            debug!(%host, "remote proxy writer lost connection");
            break;
        }
    }
}

// ---------------------------------------------------------------------------
// Reader thread
// ---------------------------------------------------------------------------

fn reader_thread(mut stream: UnixStream, host: String, event_tx: mpsc::Sender<AppEvent>) {
    loop {
        let msg: ServerMessage = match protocol::read_message(&mut stream, MAX_FRAME_SIZE) {
            Ok(msg) => msg,
            Err(protocol::FramingError::UnexpectedEof) => {
                debug!(%host, "remote proxy connection closed");
                break;
            }
            Err(e) => {
                warn!(%host, err = %e, "remote proxy read error");
                break;
            }
        };

        match msg {
            ServerMessage::Frame(frame) => {
                let _ = event_tx.blocking_send(AppEvent::RemoteFrame {
                    host: host.clone(),
                    frame,
                });
            }
            ServerMessage::ServerShutdown { reason } => {
                info!(%host, ?reason, "remote server shut down");
                break;
            }
            // Other messages (Notify, MouseCapture, etc.) are not forwarded in MVP.
            _ => {}
        }
    }

    let _ = event_tx.blocking_send(AppEvent::RemoteProxyDisconnected { host });
}

// ---------------------------------------------------------------------------
// Serialization helper
// ---------------------------------------------------------------------------

fn serialize_message(msg: &ClientMessage) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    protocol::write_message(&mut buf, msg)
        .map_err(|e| io::Error::other(format!("proxy message serialization failed: {e}")))?;
    Ok(buf)
}
