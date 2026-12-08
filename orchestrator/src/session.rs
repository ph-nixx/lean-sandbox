use crate::id_allocator::IdAllocator;
use http_body_util::{BodyExt, Full};
use hyper::{
    Method, Request, StatusCode,
    body::Bytes,
    client::conn::http1::{self, SendRequest},
    header,
};
use hyper_util::rt::TokioIo;
use std::{
    error::Error,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
};
use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt,
};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::{Duration, sleep};

const SNAPSHOT_LOAD: &[u8] = br#"{"snapshot_path":"/snap.state","mem_backend":{"backend_type":"File","backend_path":"/snap.mem"},"resume_vm":true}"#;
const GUEST_API_PATH: &'static str = "run/firecracker.socket";
const GUEST_UDS_PATH: &'static str = "run/app.socket";
const SHARED: [&'static str; 4] = ["lean.ext4", "app.ext4", "snap.mem", "snap.state"];
const ROOTFS: &'static str = "rootfs.ext4";
const ROOTFS_MODE: u32 = 0o600;
const UID_OFFSET: u32 = 20000;

/// The resource provider for a particular session that only handles creation and cleanup.
pub struct Session {
    api: SendRequest<Full<Bytes>>,
    id: u32,
    allocator: Arc<dyn IdAllocator>,
    jail_dir: PathBuf,
    vm: Child,
    vsock: PathBuf,
}

impl Session {
    pub async fn new(
        allocator: Arc<dyn IdAllocator>,
        jailer_bin: Arc<Path>,
        fc_bin: Arc<Path>,
        jailer_dir: Arc<Path>,
        base_dir: Arc<Path>,
    ) -> Result<Session, Box<dyn Error>> {
        let id = allocator.alloc()?;
        let uid = UID_OFFSET + id;
        let id_str = &id.to_string();
        let uid_str = &uid.to_string();

        let jail_dir = jailer_dir.join(id_str);
        let chroot = &jail_dir.join("root");
        tokio::fs::create_dir_all(chroot).await?;
        for s in SHARED {
            tokio::fs::hard_link(base_dir.join(s), chroot.join(s)).await?;
        }

        let guest_rootfs = &chroot.join(ROOTFS);
        tokio::fs::copy(base_dir.join(ROOTFS), guest_rootfs).await?;
        fs::set_permissions(guest_rootfs, Permissions::from_mode(ROOTFS_MODE))?;
        std::os::unix::fs::chown(guest_rootfs, Some(uid), Some(uid))?;

        // I wanted to allow the caller to pass the
        // Command but I think it's not worth it given (hard coded values are fine)
        // we are only running a single vm configuration
        // if we the caller needs to specify custom flags in the future
        // we will need to refactor this
        //
        // it might be desirable to create the --api-sock before spawning the firecracker process,
        // if we do this firecracker skips the api socket creation step which my allow use to connect
        // faster
        let mut vm = Command::new(jailer_bin.as_os_str())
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
            .spawn()?;

        let api_socket = &chroot.join(GUEST_API_PATH);
        let tick = Duration::from_millis(5);
        let timeout = Duration::from_secs(3);
        let deadline = sleep(timeout);
        tokio::pin!(deadline);
        let api = loop {
            tokio::select! {
                _ = sleep(tick) => {
                    let conn = match UnixStream::connect(api_socket).await {
                        Ok(conn) => conn,
                        Err(err) => match err.kind() {
                            ErrorKind::NotFound | ErrorKind::ConnectionRefused => continue,
                            _ => return Err(err.into()),
                        }
                    };

                    let (mut api, conn) = http1::handshake(TokioIo::new(conn)).await?;
                    tokio::spawn(conn);
                    let req = Request::builder()
                        .method(Method::PUT)
                        .uri("/snapshot/load")
                        .header(header::HOST, "localhost")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Full::new(Bytes::from_static(SNAPSHOT_LOAD)))?;

                    let res = api.send_request(req).await?;
                    let status = res.status();
                    if status != StatusCode::NO_CONTENT {
                        let res_body = res.into_body().collect().await?.to_bytes();
                        let res_body = String::from_utf8_lossy(&res_body);
                        return Err(format!(
                            "bad firecracker /snapshot/load request status code {status}: {res_body}"
                        )
                        .into());
                    }
                    break api;
                }
                ecode = vm.wait() => {
                    let code = ecode?;
                    return Err(format!("firecracker exited before its API could accept requests {code}").into());
                }
                _ = &mut deadline => {
                    return Err(format!("firecracker API was not accepting requests after {timeout:?}").into());
                }
            }
        };

        let vsock = chroot.join(GUEST_UDS_PATH);

        Ok(Session {
            id,
            allocator,
            jail_dir,
            api,
            vsock,
            vm,
        })
    }

    pub async fn cleanup(self) -> Result<(), Box<dyn Error>> {
        self.allocator.free(self.id);
        Ok(())
    }
}
