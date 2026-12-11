mod id_allocator;
mod session;

use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use id_allocator::{IdAllocator, LockingFreeStack};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    signal::unix::{SignalKind, signal},
    time::{Instant, sleep, timeout},
};
use tokio_tungstenite::{
    WebSocketStream, accept_async,
    tungstenite::{
        Error as WsError, Message,
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::session::{BoxError, Session};

/// How long shutdown waits for every session's cleanup before giving up.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// The guest vsock port `lean-agent` listens on.
const AGENT_PORT: u32 = 5000;

/// Idle needs this long with no LSP bytes in either direction.
const SILENCE: Duration = Duration::from_secs(30);
/// The vCPU check window; the first sample is taken at `SILENCE - SAMPLE_EVERY`.
const SAMPLE_EVERY: Duration = Duration::from_secs(5);
/// 10 % of one core over `SAMPLE_EVERY`, in clock ticks (USER_HZ is 100): 0.1 × 5 s × 100.
const IDLE_MAX_TICKS: u64 = 50;

/// Restores a Firecracker VM for each websocket client and relays LSP messages to Lean inside it.
#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {
    /// Port to listen on, on 127.0.0.1
    port: u16,

    /// The base snapshot directory (snap.state, snap.mem, rootfs.ext4, lean.ext4, app.ext4)
    base_dir: PathBuf,

    /// Highest session id; the session uid is 20000 + id
    #[arg(long, default_value_t = 9999)]
    max_n: u32,

    /// Initial capacity of the free id stack (preallocation only, not a limit)
    #[arg(long, default_value_t = 64)]
    free_stack_capacity: u32,

    /// The jailer binary
    #[arg(long, default_value = "/usr/local/bin/jailer")]
    jailer: PathBuf,

    /// The Firecracker binary the jailer execs
    #[arg(long, default_value = "/usr/local/bin/firecracker")]
    firecracker: PathBuf,

    /// Where the jailer builds jails: /srv/jailer/<file name of --firecracker>
    #[arg(long, default_value = "/srv/jailer/firecracker")]
    jail_dir: PathBuf,
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let cli = Cli::parse();
    let port = cli.port;
    assert!(
        cli.base_dir.is_dir(),
        "{} not a directory",
        cli.base_dir.display()
    );
    let base_dir: Arc<Path> = Arc::from(cli.base_dir);
    let jailer_bin: Arc<Path> = Arc::from(cli.jailer);
    let fc_bin: Arc<Path> = Arc::from(cli.firecracker);
    let jailer_dir: Arc<Path> = Arc::from(cli.jail_dir);
    let allocator: Arc<dyn IdAllocator> =
        Arc::new(LockingFreeStack::new(cli.max_n, cli.free_stack_capacity));

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    // Cancelling `shutdown` tells every session to end; `sessions` waits for their cleanup.
    let shutdown = CancellationToken::new();
    let sessions = TaskTracker::new();

    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    println!("listening on 127.0.0.1:{}", port);
    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(_) => {
                    // decide how to handle error on connection
                    continue;
                }
            },
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
        };
        let allocator = allocator.clone();
        let jailer_bin = jailer_bin.clone();
        let fc_bin = fc_bin.clone();
        let jailer_dir = jailer_dir.clone();
        let base_dir = base_dir.clone();
        let shutdown = shutdown.clone();
        sessions.spawn(async move {
            match accept_async(stream).await {
                Ok(ws) => {
                    handle_session(
                        ws, allocator, jailer_bin, fc_bin, jailer_dir, base_dir, shutdown,
                    )
                    .await;
                }
                Err(_) => {
                    // decide how to handle error during websocket protocol upgrade
                }
            }
        });
    }

    // Stop accepting, end every session, and wait for each one's cleanup.
    drop(listener);
    shutdown.cancel();
    sessions.close();
    if timeout(SHUTDOWN_TIMEOUT, sessions.wait()).await.is_err() {
        return Err(io::Error::other(format!(
            "sessions still cleaning up after {SHUTDOWN_TIMEOUT:?}"
        )));
    }
    Ok(())
}

async fn handle_session(
    mut ws: WebSocketStream<TcpStream>,
    allocator: Arc<dyn IdAllocator>,
    jailer_bin: Arc<Path>,
    fc_bin: Arc<Path>,
    jailer_dir: Arc<Path>,
    base_dir: Arc<Path>,
    shutdown: CancellationToken,
) {
    let session = match Session::new(allocator, jailer_bin, fc_bin, jailer_dir, base_dir).await {
        Ok(session) => session,
        // decide what to do with the errs
        Err(err) => {
            eprintln!("{err:?}");
            close(&mut ws, CloseCode::Error).await;
            return;
        }
    };
    if let Err((code, err)) = run_session(&mut ws, &session, &shutdown).await {
        eprintln!("{err:?}");
        close(&mut ws, code).await;
    }

    // The only cleanup point once the session exists: every exit from run_session ends here.
    if let Err(err) = session.cleanup().await {
        // decide what to do with cleanup errors
        eprint!("{err:?}");
    }
}

/// Sends a close frame with `code` and no reason text; internal details stay in the log.
async fn close(ws: &mut WebSocketStream<TcpStream>, code: CloseCode) {
    let frame = CloseFrame {
        code,
        reason: "".into(),
    };
    if let Err(err) = ws.close(Some(frame)).await {
        eprintln!("{err:?}");
    }
}

/// Tags an error with close code 1011 (unexpected condition), the code for every failure
/// except a binary message.
fn internal<E: Into<BoxError>>(err: E) -> (CloseCode, BoxError) {
    (CloseCode::Error, err.into())
}

/// The session state reconciliation loop.
/// The loop is always measuring if the user is idle so it can snapshot and stop the vm.
async fn run_session(
    ws: &mut WebSocketStream<TcpStream>,
    session: &Session,
    shutdown: &CancellationToken,
) -> Result<(), (CloseCode, BoxError)> {
    let mut conn = session
        .vsock(AGENT_PORT, Duration::from_secs(3))
        .await
        .map_err(internal)?;
    // Bytes from the agent that do not yet form a whole LSP message.
    let mut from_agent = Vec::new();
    // Stage 1 waits for `SILENCE - SAMPLE_EVERY` after the last byte, stage 2 samples every `SAMPLE_EVERY`.
    let idle = sleep(SILENCE - SAMPLE_EVERY);
    tokio::pin!(idle);
    let mut last_ticks: Option<u64> = None;
    loop {
        // The branches are cancel safe: `next` and `read_buf` lose nothing if another branch wins.
        // Each branch evaluates to whether LSP bytes passed.
        let traffic = tokio::select! {
            msg = ws.next() => match msg {
                None | Some(Err(WsError::ConnectionClosed)) => return Ok(()),
                Some(Err(err)) => return Err(internal(err)),
                Some(Ok(Message::Text(body))) => {
                    conn.write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes()).await.map_err(internal)?;
                    conn.write_all(body.as_bytes()).await.map_err(internal)?;
                    conn.flush().await.map_err(internal)?;
                    true
                }
                Some(Ok(Message::Binary(_))) => {
                    return Err((
                        CloseCode::Unsupported,
                        "client sent a binary websocket message; only text is accepted".into(),
                    ));
                }

                // Pings and pongs are keep-alives, not LSP traffic, so they do not count as activity.
                Some(Ok(Message::Close(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => false,
            },
            n = conn.read_buf(&mut from_agent) => {
                if n.map_err(internal)? == 0 {
                    return Err(internal("lean-agent closed the vsock connection"));
                }

                while let Some(body) = take_lsp_message(&mut from_agent).map_err(internal)? {
                    ws.send(Message::text(body)).await.map_err(internal)?;
                }
                true
            }
            _ = shutdown.cancelled() => {
                return Err((CloseCode::Away, "orchestrator shutting down".into()));
            }
            _ = &mut idle => {
                let ticks = session.vcpu_ticks().map_err(internal)?;
                if let Some(last) = last_ticks
                    && ticks.saturating_sub(last) <= IDLE_MAX_TICKS
                {
                    // M3: pause, snapshot and stop the VM here. Until then, log and start over.
                    eprintln!("session idle");
                    last_ticks = None;
                    idle.as_mut().reset(Instant::now() + SILENCE - SAMPLE_EVERY);
                } else {
                    last_ticks = Some(ticks);
                    idle.as_mut().reset(Instant::now() + SAMPLE_EVERY);
                }
                false
            }
        };
        if traffic {
            last_ticks = None;
            idle.as_mut().reset(Instant::now() + SILENCE - SAMPLE_EVERY);
        }
    }
}

/// Removes one complete LSP message from the front of `buf` and returns its body, or `None`
/// if `buf` does not hold a whole message yet. Only `Content-Length` is read.
fn take_lsp_message(buf: &mut Vec<u8>) -> Result<Option<String>, BoxError> {
    let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(None);
    };
    let header = std::str::from_utf8(&buf[..header_end])?;
    let len: usize = header
        .split("\r\n")
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim())
        })
        .ok_or("LSP header from Lean without Content-Length")?
        .parse()?;
    let body_start = header_end + 4;
    if buf.len() < body_start + len {
        return Ok(None);
    }

    let body = String::from_utf8(buf[body_start..body_start + len].to_vec())?;
    buf.drain(..body_start + len);
    Ok(Some(body))
}

#[cfg(test)]
mod tests {
    use super::take_lsp_message;

    #[test]
    fn take_lsp_message_frames() {
        // A whole message, followed by the start of the next one.
        let mut buf = b"Content-Length: 2\r\n\r\n{}Content-Len".to_vec();
        assert_eq!(take_lsp_message(&mut buf).unwrap().as_deref(), Some("{}"));
        assert_eq!(buf, b"Content-Len");
        assert_eq!(take_lsp_message(&mut buf).unwrap(), None);

        // A header that is complete but a body that is not.
        let mut buf = b"Content-Length: 5\r\n\r\n{\"a".to_vec();
        assert_eq!(take_lsp_message(&mut buf).unwrap(), None);
        buf.extend_from_slice(b"\"}");
        assert_eq!(
            take_lsp_message(&mut buf).unwrap().as_deref(),
            Some("{\"a\"}")
        );
        assert!(buf.is_empty());

        let mut buf = "Content-Type: x\r\ncontent-length: 4\r\n\r\n\"é\""
            .as_bytes()
            .to_vec();
        assert_eq!(
            take_lsp_message(&mut buf).unwrap().as_deref(),
            Some("\"é\"")
        );

        // A header without Content-Length is an error.
        let mut buf = b"Content-Type: x\r\n\r\n{}".to_vec();
        assert!(take_lsp_message(&mut buf).is_err());
    }
}
