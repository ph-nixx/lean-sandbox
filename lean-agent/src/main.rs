use std::{
    io::{Read, Write, pipe},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread::spawn,
};

use vsock::{VMADDR_CID_ANY, VsockAddr, VsockListener, VsockStream};

// use vsock::{VMADDR_CID_ANY, VsockAddr, VsockListener, VsockStream};

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let port = args
        .get(1)
        .expect("args[1] is a port")
        .parse::<u32>()
        .expect("port is a valid u32");

    let (agent_reader, mut agent_writer) = pipe()?;
    let (mut lean_reader, lean_writer) = pipe()?;
    let mut lean = Command::new("lean")
        .arg("--server")
        .stdin(agent_reader)
        .stdout(lean_writer)
        .stderr(Stdio::inherit())
        .spawn()?;

    spawn(move || {
        let ecode = lean.wait();
        eprint!("lean server process exited before the agent");
        match ecode {
            Ok(status) => std::process::exit(
                status
                    .code()
                    .map_or(1, |code| if code == 0 { 1 } else { code }),
            ),
            Err(err) => {
                eprint!("{:?}", err);
                std::process::exit(err.raw_os_error().unwrap_or(1));
            }
        }
    });

    let conn_setter: Arc<Mutex<Option<Arc<VsockStream>>>> = Arc::new(Mutex::new(None));
    let conn_writer = conn_setter.clone();
    spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            let n = match lean_reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(m) => m,
            };

            let shared_conn = {
                let lock = conn_writer.lock().unwrap();
                lock.clone()
            };
            if let Some(conn) = shared_conn {
                let _ = (&*conn).write_all(&buf[..n]);
            }
        }
    });

    let listener = VsockListener::bind(&VsockAddr::new(VMADDR_CID_ANY, port))?;
    for conn in listener.incoming() {
        match conn {
            Ok(conn) => {
                let shared_conn = Arc::new(conn);
                let conn = shared_conn.clone();
                {
                    let mut lock = conn_setter.lock().unwrap();
                    *lock = Some(shared_conn);
                }

                let mut buf = [0u8; 8192];
                loop {
                    let n = match (&*conn).read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    if agent_writer.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
            Err(_) => {
                // decide what to do if incoming request erros
            }
        };
    }
    Ok(())
}
