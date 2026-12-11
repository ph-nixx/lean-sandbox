use crate::id_allocator::IdAllocator;
use http_body_util::{BodyExt, Full};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    client::conn::http1::{self, SendRequest},
    header,
};
use hyper_util::rt::TokioIo;
use std::{
    alloc,
    error::Error,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::Arc,
};
use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::{Duration, sleep};

/// Errors cross `.await` points inside spawned tasks, so they must be `Send + Sync`.
pub type BoxError = Box<dyn Error + Send + Sync>;

const SNAPSHOT_LOAD: &[u8] = br#"{"snapshot_path":"/snap.state","mem_backend":{"backend_type":"File","backend_path":"/snap.mem"},"resume_vm":true}"#;
const GUEST_API_PATH: &'static str = "run/firecracker.socket";
const GUEST_UDS_PATH: &'static str = "run/app.socket";
const SHARED: [&'static str; 4] = ["lean.ext4", "app.ext4", "snap.mem", "snap.state"];
const ROOTFS: &'static str = "rootfs.ext4";
const ROOTFS_MODE: u32 = 0o600;

/// Host-side settings every session needs, taken from the orchestrator's command line.
pub struct SessionConfig {
    pub jailer_bin: PathBuf,
    pub fc_bin: PathBuf,
    /// Where the jailer builds jails: `/srv/jailer/<file name of fc_bin>`.
    pub jailer_dir: PathBuf,
    pub base_dir: PathBuf,
    /// A session's uid is `uid_offset + id`.
    pub uid_offset: u32,
    /// How long to wait for Firecracker's API to come up and load the snapshot.
    pub load_timeout: Duration,
    /// How long to wait between attempts while polling a socket.
    pub retry_interval: Duration,
}

/// The resource provider for a particular session that only handles creation and cleanup.
pub struct Session {
    api: SendRequest<Full<Bytes>>,
    vsock: PathBuf,
    id: (u32, Arc<dyn IdAllocator>),
    jail_dir: PathBuf,
    vm: Child,
}

#[derive(Default)]
struct Resources {
    id: Option<(u32, Arc<dyn IdAllocator>)>,
    jail_dir: Option<PathBuf>,
    vm: Option<Child>,
}

impl Session {
    /// Opens a stream to guest vsock `port` through Firecracker's host-side socket, retrying
    /// until the guest is listening or `timeout` passes. Keep using the returned `BufReader`:
    /// it may already hold bytes the guest sent right after the `OK` line.
    pub async fn vsock(
        &self,
        port: u32,
        timeout: Duration,
        retry_interval: Duration,
    ) -> Result<BufReader<UnixStream>, BoxError> {
        tokio::time::timeout(timeout, async {
            loop {
                let mut stream = UnixStream::connect(&self.vsock).await?;
                stream
                    .write_all(format!("CONNECT {port}\n").as_bytes())
                    .await?;
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).await? == 0 {
                    // Firecracker closes the connection when nothing listens on `port` yet.
                    sleep(retry_interval).await;
                    continue;
                }
                if !line.starts_with("OK ") {
                    return Err(BoxError::from(format!("unexpected vsock reply: {line:?}")));
                }
                return Ok(reader);
            }
        })
        .await
        .map_err(|_| format!("guest vsock port {port} not reachable after {timeout:?}"))?
    }

    /// CPU time, in clock ticks, that this VM's vCPU threads (`fc_vcpu N`) have used so far.
    /// Read from the host's /proc, so the guest cannot fake it.
    pub fn vcpu_ticks(&self) -> io::Result<u64> {
        let pid = self
            .vm
            .id()
            .ok_or_else(|| io::Error::other("firecracker has exited"))?;
        let mut total = 0;
        for task in std::fs::read_dir(format!("/proc/{pid}/task"))? {
            let stat = std::fs::read_to_string(task?.path().join("stat"))?;
            // "tid (comm) state ...": comm can contain spaces and ')', so split at the last ')'.
            let Some((head, rest)) = stat.rsplit_once(')') else {
                continue;
            };
            if !head.contains("(fc_vcpu") {
                continue;
            }
            // `rest` starts at field 3 (state); utime and stime are fields 14 and 15 (proc(5)).
            let mut fields = rest.split_whitespace().skip(11);
            for _ in 0..2 {
                let field = fields
                    .next()
                    .ok_or_else(|| io::Error::other("short /proc stat line"))?;
                total += field.parse::<u64>().map_err(io::Error::other)?;
            }
        }
        Ok(total)
    }

    /// Sends one request to this VM's Firecracker API and returns the response; the caller checks the status.
    pub async fn api(
        &mut self,
        method: Method,
        uri: &str,
        body: Bytes,
    ) -> Result<Response<Incoming>, BoxError> {
        api_request(&mut self.api, method, uri, body).await
    }

    pub async fn new(
        allocator: Arc<dyn IdAllocator>,
        config: &SessionConfig,
    ) -> Result<Session, BoxError> {
        let mut resources = Resources::default();
        match Session::create_session(&mut resources, allocator, config).await {
            Ok((api, vsock)) => Ok(Session {
                api: api,
                vsock: vsock,
                id: resources.id.unwrap(),
                jail_dir: resources.jail_dir.unwrap(),
                vm: resources.vm.unwrap(),
            }),
            Err(err) => match resources.cleanup().await {
                Ok(()) => Err(err),
                Err(cleanup_err) => Err(format!("{err} (cleanup error: {cleanup_err})").into()),
            },
        }
    }

    async fn create_session(
        resources: &mut Resources,
        allocator: Arc<dyn IdAllocator>,
        config: &SessionConfig,
    ) -> Result<(SendRequest<Full<Bytes>>, PathBuf), BoxError> {
        let SessionConfig {
            jailer_bin,
            fc_bin,
            jailer_dir,
            base_dir,
            uid_offset,
            load_timeout,
            retry_interval,
        } = config;
        let id = allocator.alloc()?;
        let uid = uid_offset + id;
        let id_str = &id.to_string();
        let uid_str = &uid.to_string();
        resources.id = Some((id, allocator));

        let jail_dir = jailer_dir.join(id_str);
        let chroot = &jail_dir.join("root");
        resources.jail_dir = Some(jail_dir);
        tokio::fs::create_dir_all(chroot).await?;
        for s in SHARED {
            tokio::fs::hard_link(base_dir.join(s), chroot.join(s)).await?;
        }

        let guest_rootfs = &chroot.join(ROOTFS);
        tokio::fs::copy(base_dir.join(ROOTFS), guest_rootfs).await?;
        fs::set_permissions(guest_rootfs, Permissions::from_mode(ROOTFS_MODE))?;
        std::os::unix::fs::chown(guest_rootfs, Some(uid), Some(uid))?;
        let vm = resources.vm.insert(
            Command::new(jailer_bin.as_os_str())
                .arg("--id")
                .arg(id_str)
                .arg("--uid")
                .arg(uid_str)
                .arg("--gid")
                .arg(uid_str)
                .arg("--exec-file")
                .arg(fc_bin.as_os_str())
                .arg("--cgroup-version")
                .arg("2")
                .arg("--")
                .arg("--enable-pci") // creates every virtio device on a PCI bus, recommended for better performance
                .spawn()?,
        );

        let api_socket = &chroot.join(GUEST_API_PATH);
        let api = tokio::time::timeout(
            *load_timeout,
            load_snapshot(api_socket, Bytes::from_static(SNAPSHOT_LOAD), vm, *retry_interval),
        )
        .await
        .map_err(|_| format!("firecracker API was not accepting requests after {load_timeout:?}"))??;

        let vsock = chroot.join(GUEST_UDS_PATH);
        Ok((api, vsock))
    }

    pub async fn cleanup(self) -> Result<(), BoxError> {
        Resources {
            id: Some(self.id),
            vm: Some(self.vm),
            jail_dir: Some(self.jail_dir),
        }
        .cleanup()
        .await
    }
}

async fn load_snapshot(
    api_socket: &Path,
    body: Bytes,
    vm: &mut Child,
    tick: Duration,
) -> Result<SendRequest<Full<Bytes>>, BoxError> {
    loop {
        tokio::select! {
            _ = sleep(tick) => {
                let conn = match UnixStream::connect(api_socket).await {
                    Ok(conn) => conn,
                    Err(err) => match err.kind() {
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused => continue,
                        _ => return Err(BoxError::from(err)),
                    }
                };

                let (mut api, conn) = http1::handshake(TokioIo::new(conn)).await?;
                tokio::spawn(conn);
                let res = api_request(&mut api, Method::PUT, "/snapshot/load", body).await?;
                let status = res.status();
                if status != StatusCode::NO_CONTENT {
                    let res_body = res.into_body().collect().await?.to_bytes();
                    let res_body = String::from_utf8_lossy(&res_body);
                    return Err(format!(
                        "bad firecracker /snapshot/load request status code {status}: {res_body}"
                    )
                    .into());
                }
                return Ok(api);
            }
            ecode = vm.wait() => {
                let code = ecode?;
                return Err(format!("firecracker exited before its API could accept requests {code}").into());
            }
        }
    }
}

impl Resources {
    pub async fn cleanup(self) -> Result<(), BoxError> {
        if let Some(mut vm) = self.vm {
            vm.kill().await?;
        }

        if let Some(jail_dir) = self.jail_dir {
            match tokio::fs::remove_dir_all(jail_dir).await {
                Err(err) => match err.kind() {
                    ErrorKind::NotFound => {}
                    _ => return Err(err.into()),
                },
                _ => {}
            };
        }

        if let Some((id, allocator)) = self.id {
            allocator.free(id);
        }
        Ok(())
    }
}

/// Builds a Firecracker API request (JSON body, `Host: localhost`) and sends it on `api`.
async fn api_request(
    api: &mut SendRequest<Full<Bytes>>,
    method: Method,
    uri: &str,
    body: Bytes,
) -> Result<Response<Incoming>, BoxError> {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(body))?;
    Ok(api.send_request(req).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id_allocator::LockingFreeStack;

    #[tokio::test]
    async fn resources_are_cleanedup_or_leaked_correctly() {
        Resources {
            ..Default::default()
        }
        .cleanup()
        .await
        .expect("all resources are None but a cleanup error still occured");

        // a fresh directory that is deleted on drop
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        Resources {
            jail_dir: Some(dir.clone()),
            ..Default::default()
        }
        .cleanup()
        .await
        .expect("dir failed to be cleanup");
        assert!(
            !dir.exists(),
            "dir exists when cleanup should have removed it"
        );

        let allocator = LockingFreeStack::new(1, 1);
        let id = allocator.alloc().unwrap();
        assert!(allocator.alloc().is_err(), "all ids are not exhausted");
        let arc = Arc::new(allocator);
        Resources {
            id: Some((id, arc.clone())),
            ..Default::default()
        }
        .cleanup()
        .await
        .expect("the id allocator errored during cleanup");
        arc.alloc().expect("cleanup did not free the allocation");

        let allocator = LockingFreeStack::new(1, 1);
        let id = allocator.alloc().unwrap();
        assert!(allocator.alloc().is_err(), "all ids are not exhausted");
        let arc = Arc::new(allocator);
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_path_buf();
        assert!(
            Resources {
                jail_dir: Some(path),
                id: Some((id, arc.clone())),
                ..Default::default()
            }
            .cleanup()
            .await
            .is_err(),
            "cleanup should have errored while removing jail_dir"
        );
        assert!(
            arc.alloc().is_err(),
            "cleanup freed the id instead of leaking it"
        );

        // a real child process standing in for the VM
        let vm = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = vm.id().expect("sleep exited before cleanup");
        Resources {
            vm: Some(vm),
            ..Default::default()
        }
        .cleanup()
        .await
        .expect("cleanup failed to kill the vm");
        // kill() also waits, so the process is reaped and its /proc entry is gone
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "vm process {pid} is still running after cleanup"
        );

        // a jail_dir that never existed counts as already cleaned up, so the id is freed
        let allocator = LockingFreeStack::new(1, 1);
        let id = allocator.alloc().unwrap();
        assert!(allocator.alloc().is_err(), "all ids are not exhausted");
        let arc = Arc::new(allocator);
        let tmp = tempfile::TempDir::new().unwrap();
        let missing = tmp.path().join("never-created");
        Resources {
            jail_dir: Some(missing),
            id: Some((id, arc.clone())),
            ..Default::default()
        }
        .cleanup()
        .await
        .expect("cleanup treated a missing jail_dir as an error");
        arc.alloc()
            .expect("cleanup did not free the id after a missing jail_dir");
    }
}
