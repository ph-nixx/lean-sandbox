mod id_allocator;
mod session;

use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use id_allocator::{IdAllocator, LockingFreeStack};
use std::{io, path::PathBuf, sync::Arc, time::Duration};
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

use crate::session::{BoxError, Session, SessionConfig};

/// The per-session settings `run_session` needs, taken from the command line.
#[derive(Clone, Copy)]
struct RelayConfig {
    agent_port: u32,
    evict_duration: Duration,
    sample_duration: Duration,
    out_quiet_duration: Duration,
    /// `H1` limit over one `sample_duration` window, in clock ticks.
    idle_max_ticks: u64,
    agent_connect_timeout: Duration,
    retry_interval: Duration,
}

/// Restores a Firecracker VM for each websocket client and relay_cfgs LSP messages to Lean inside it.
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

    /// The guest vsock port lean-agent listens on
    #[arg(long, default_value_t = 5000)]
    agent_port: u32,

    /// Seconds without client input before an idle VM is evicted (T_evict). It also covers H2′
    /// (no input for 5 s), which must stay above Lean's 3 s inlay hint delay: below about 8 s,
    /// H2′ needs its own check
    #[arg(long, default_value_t = 30)]
    evict_duration: u64,

    /// Seconds of the vCPU check window (H1); must be shorter than --evict-duration
    #[arg(long, default_value_t = 5)]
    sample_duration: u64,

    /// Seconds nothing may have gone out to the client before a snapshot (H2-out)
    #[arg(long, default_value_t = 1)]
    out_quiet_duration: u64,

    /// Highest vCPU use, in percent of one core over --sample-duration, that counts as idle (H1)
    #[arg(long, default_value_t = 10)]
    idle_cpu_percent: u64,

    /// Seconds shutdown waits for every session's cleanup before giving up
    #[arg(long, default_value_t = 10)]
    shutdown_timeout: u64,

    /// A session's uid is this plus its id; uid_offset + max_n must stay below 65534 (nobody)
    #[arg(long, default_value_t = 20000)]
    uid_offset: u32,

    /// Seconds to wait for Firecracker's API to come up and load the snapshot
    #[arg(long, default_value_t = 3)]
    load_timeout: u64,

    /// Seconds to wait for lean-agent to answer CONNECT after the restore
    #[arg(long, default_value_t = 3)]
    agent_connect_timeout: u64,

    /// Milliseconds between attempts while polling the API and vsock sockets
    #[arg(long, default_value_t = 5)]
    retry_interval_ms: u64,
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
    assert!(
        cli.uid_offset
            .checked_add(cli.max_n)
            .is_some_and(|top| top < 65534),
        "--uid-offset + --max-n must stay below 65534 (nobody)"
    );
    let retry_interval = Duration::from_millis(cli.retry_interval_ms);
    let session_cfg = Arc::new(SessionConfig {
        jailer_bin: cli.jailer,
        fc_bin: cli.firecracker,
        jailer_dir: cli.jail_dir,
        base_dir: cli.base_dir,
        uid_offset: cli.uid_offset,
        load_timeout: Duration::from_secs(cli.load_timeout),
        retry_interval,
    });
    let allocator: Arc<dyn IdAllocator> =
        Arc::new(LockingFreeStack::new(cli.max_n, cli.free_stack_capacity));
    assert!(
        0 < cli.sample_duration && cli.sample_duration < cli.evict_duration,
        "--sample-duration must be at least 1 and shorter than --evict-duration"
    );
    let relay_cfg = RelayConfig {
        agent_port: cli.agent_port,
        evict_duration: Duration::from_secs(cli.evict_duration),
        sample_duration: Duration::from_secs(cli.sample_duration),
        out_quiet_duration: Duration::from_secs(cli.out_quiet_duration),
        // A clock tick is 1/100 s (USER_HZ), so 1 % of one core is 1 tick per second.
        idle_max_ticks: cli.idle_cpu_percent * cli.sample_duration,
        agent_connect_timeout: Duration::from_secs(cli.agent_connect_timeout),
        retry_interval,
    };
    let shutdown_timeout = Duration::from_secs(cli.shutdown_timeout);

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
        let session_cfg = session_cfg.clone();
        let shutdown = shutdown.clone();
        sessions.spawn(async move {
            match accept_async(stream).await {
                Ok(ws) => {
                    handle_session(ws, allocator, session_cfg, relay_cfg, shutdown).await;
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
    if timeout(shutdown_timeout, sessions.wait()).await.is_err() {
        return Err(io::Error::other(format!(
            "sessions still cleaning up after {shutdown_timeout:?}"
        )));
    }
    Ok(())
}

async fn handle_session(
    mut ws: WebSocketStream<TcpStream>,
    allocator: Arc<dyn IdAllocator>,
    session_cfg: Arc<SessionConfig>,
    relay_cfg: RelayConfig,
    shutdown: CancellationToken,
) {
    let session = match Session::new(allocator, &session_cfg).await {
        Ok(session) => session,
        // decide what to do with the errs
        Err(err) => {
            eprintln!("{err:?}");
            close(&mut ws, CloseCode::Error).await;
            return;
        }
    };
    if let Err((code, err)) = run_session(&mut ws, &session, &shutdown, relay_cfg).await {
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
    relay_cfg: RelayConfig,
) -> Result<(), (CloseCode, BoxError)> {
    let RelayConfig {
        agent_port,
        evict_duration,
        sample_duration,
        out_quiet_duration,
        idle_max_ticks,
        agent_connect_timeout,
        retry_interval,
    } = relay_cfg;
    let mut conn = session
        .vsock(agent_port, agent_connect_timeout, retry_interval)
        .await
        .map_err(internal)?;
    // Bytes from the agent that do not yet form a whole LSP message.
    let mut from_agent = Vec::new();
    // Stage 1 waits `evict_duration - sample_duration` after the last input; stage 2 samples every `sample_duration`.
    // Only input resets it: output from Lean never starts new work, so it only has to be quiet
    // for `out_quiet_duration` at the moment of the decision.
    let idle = sleep(evict_duration - sample_duration);
    tokio::pin!(idle);
    let mut last_ticks: Option<u64> = None;
    let mut last_out = Instant::now();
    loop {
        // The branches are cancel safe: `next` and `read_buf` lose nothing if another branch wins.
        // Each branch evaluates to whether LSP bytes came in from the client.
        let input = tokio::select! {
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
                last_out = Instant::now();
                false
            }
            _ = shutdown.cancelled() => {
                return Err((CloseCode::Away, "orchestrator shutting down".into()));
            }
            _ = &mut idle => {
                let ticks = session.vcpu_ticks().map_err(internal)?;
                if let Some(last) = last_ticks
                    && ticks.saturating_sub(last) <= idle_max_ticks
                {
                    if last_out.elapsed() < out_quiet_duration {
                        // `H2-out` fails: wait until output has been quiet long enough. Keep the old
                        // sample; a CPU window longer than `sample_duration` only makes `H1` stricter.
                        idle.as_mut().reset(last_out + out_quiet_duration);
                    } else {
                        // M3: pause, snapshot and stop the VM here. Until then, log and start over.
                        eprintln!("session idle");
                        last_ticks = None;
                        idle.as_mut().reset(Instant::now() + evict_duration - sample_duration);
                    }
                } else {
                    last_ticks = Some(ticks);
                    idle.as_mut().reset(Instant::now() + sample_duration);
                }

                false
            }
        };
        if input {
            last_ticks = None;
            idle.as_mut()
                .reset(Instant::now() + evict_duration - sample_duration);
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
