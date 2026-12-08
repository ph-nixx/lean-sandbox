mod id_allocator;
mod session;

use id_allocator::IdAllocator;
use std::{env::args, io, path::Path, sync::Arc};
use tokio::net::TcpListener;
use tokio_tungstenite::{WebSocketStream, accept_async};

async fn handle_session<S>(
    ws: WebSocketStream<S>,
    jailer_dir: Arc<Path>,
    base_dir: Arc<Path>,
    id: Arc<dyn IdAllocator>,
) {
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let args: Vec<String> = args().collect();
    let port = args
        .get(1)
        .expect("usage: ./orchestrator [port: u16] [base_path]")
        .parse::<u16>()
        .expect("port is a valid u16");
    let base_path = args
        .get(2)
        .expect("usage: ./orchestrator [port] [base_path: String]");
    let base_dir = Path::new(base_path);
    assert!(base_dir.is_dir(), "{} not a directory", base_dir.display());
    let base_dir: Arc<Path> = Arc::from(base_dir);

    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    println!("listening on 127.0.0.1:{}", port);
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(_) => {
                // decide how to handle error on connection
                continue;
            }
        };
        let base_dir = base_dir.clone();
        tokio::spawn(async move {
            match accept_async(stream).await {
                Ok(ws) => {} // handle_session(ws, base_dir).await,
                Err(_) => {
                    // decide how to handle error during websocket protocol upgrade
                }
            }
        });
    }
}
