import json
import os
import shutil
import socket
import subprocess
import time
from http import HTTPMethod
from http.client import HTTPConnection
from pathlib import Path

APIRequestFailed = Exception
BadVsockResponse = Exception("expected the response to start with OK")
UnexpectedVCPUCount = Exception

# shared host resources
FC = Path("/usr/local/bin/firecracker")
JAILER = Path("/usr/local/bin/jailer")
SHARED = Path("/srv/jailer/shared")
KERNEL = SHARED / "vmlinux"
ROOTFS = SHARED / "rootfs.ext4"
LEAN = SHARED / "lean.ext4"
LEAN_AGENT = SHARED / "app.ext4"

JAIL_ID = "base"
JAIL_UID = 19999
JAIL_GID = 19999
JAILER_DIR = Path("/srv/jailer/firecracker")
JAIL = JAILER_DIR / JAIL_ID
CHROOT = JAIL / "root"

SOCKETS = CHROOT / "run"
API_SOCKET = SOCKETS / "firecracker.socket"
VSOCK_SOCKET = SOCKETS / "app.socket"

# resources relative to guest
GUEST_KERNEL = "/vmlinux"
GUEST_ROOTFS = "/rootfs.ext4"
GUEST_LEAN = "/lean.ext4"
GUEST_LEAN_AGENT = "/app.ext4"
GUEST_VSOCK_UDS = "/run/app.socket"
GUEST_SNAP_STATE = "/snap.state"
GUEST_SNAP_MEM = "/snap.mem"

# VM configuration
KERNEL_BOOT_ARGS = "console=ttyS0 reboot=k panic=1"
VCPU_COUNT = 2
MEM_SIZE_MIB = 1024
TRACK_DIRTY_PAGES = False
VSOCK_CID = 3
BALLOON_AMOUNT_MIB = 0
BALLOON_DEFLATE_ON_OOM = True
BALLOON_STATS_INTERVAL_S = 1

LEAN_AGENT_PORT = 5000
LEAN_AGENT_TIMEOUT_S = 120
LEAN_AGENT_DELAY_S = 0.1

H1_MAX_TICKS = 50
H1_WINDOW_S = 5.0
IDLE_TIMEOUT_S = 120
VCPU_THREAD_PREFIX = "fc_vcpu"

# artifact
OUT_DIR = SHARED / "base"
OUT_DIR_NEW = SHARED / "base.new"  # the new snapshot is assembled here
OUT_DIR_OLD = SHARED / "base.old"  # the previous snapshot, moved aside during the swap
OUT_FILES = ("snap.state", "snap.mem", "rootfs.ext4")
OUT_UID = 0
OUT_GID = 0
OUT_MODE = 0o444

TERMINATE_WAIT_S = 5

SOCKETS.mkdir(parents=True, exist_ok=True)
os.chown(SOCKETS, JAIL_UID, JAIL_GID)
shutil.rmtree(JAIL, ignore_errors=True)
SOCKETS.mkdir(parents=True)
(CHROOT / GUEST_KERNEL[1:]).hardlink_to(KERNEL)
(CHROOT / GUEST_LEAN[1:]).hardlink_to(LEAN)
(CHROOT / GUEST_LEAN_AGENT[1:]).hardlink_to(LEAN_AGENT)

ROOTFS.copy(CHROOT / GUEST_ROOTFS[1:])
os.chown((CHROOT / GUEST_ROOTFS[1:]), JAIL_UID, JAIL_GID)


def connected_unix_socket(
    path: Path, timeout_s: int = 5, delay_s: float = 0.1
) -> socket.socket:
    deadline = time.monotonic() + timeout_s
    while True:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            s.connect(str(path))
            return s
        except (ConnectionRefusedError, FileNotFoundError):
            s.close()
            if deadline < time.monotonic():
                raise

            time.sleep(delay_s)


def use_api(client: HTTPConnection):
    def request(method: HTTPMethod, path: str, body: dict):
        client.request(
            method,
            path,
            body=json.dumps(body),
            headers={"Content-Type": "application/json"},
        )
        response = client.getresponse()
        response_body = response.read()
        if response.status != 204:
            raise APIRequestFailed(
                {
                    "status": response.status,
                    "response": response_body,
                    "method": method,
                    "path": path,
                    "body": body,
                }
            )

    return request


type UtimeStime = tuple[int, int]


def fc_vcpu_times(pid: int) -> list[UtimeStime]:
    stats = []
    tids = os.listdir(f"/proc/{pid}/task")

    for tid in tids:
        try:
            thread_name = Path(f"/proc/{pid}/task/{tid}/comm").read_text()
            if not thread_name.startswith(VCPU_THREAD_PREFIX):
                continue

            thread_stats = Path(f"/proc/{pid}/task/{tid}/stat").read_text()
            field_3_first_byte = thread_stats.rfind(")") + 1

            # field 3 is index 0
            splits = 13
            remaing = thread_stats[field_3_first_byte:].split(maxsplit=splits)

            # in the original stat file https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html
            # the index of each field is the field number reduced by 1
            # but remaing starts with field 3 so to get the index we reduce the field number by 3
            stats.append((int(remaing[11]), int(remaing[12])))

        except FileNotFoundError:
            continue

    if len(stats) != VCPU_COUNT:
        raise UnexpectedVCPUCount

    return stats


vm = subprocess.Popen(
    [
        str(JAILER),
        "--id",
        JAIL_ID,
        "--exec-file",
        str(FC),
        "--uid",
        str(JAIL_UID),
        "--gid",
        str(JAIL_GID),
        "--cgroup-version",
        "2",
        "--",
        "--enable-pci",
    ]
)

client = HTTPConnection("localhost")
client.sock = connected_unix_socket(API_SOCKET)
api = use_api(client)

try:
    api(
        HTTPMethod.PUT,
        "/machine-config",
        {
            "vcpu_count": VCPU_COUNT,
            "mem_size_mib": MEM_SIZE_MIB,
            "track_dirty_pages": TRACK_DIRTY_PAGES,
        },
    )
    api(
        HTTPMethod.PUT,
        "/boot-source",
        {
            "kernel_image_path": GUEST_KERNEL,
            "boot_args": KERNEL_BOOT_ARGS,
        },
    )
    api(
        HTTPMethod.PUT,
        "/drives/rootfs",
        {
            "drive_id": "rootfs",
            "path_on_host": GUEST_ROOTFS,
            "is_root_device": True,
            "is_read_only": False,
        },
    )
    api(
        HTTPMethod.PUT,
        "/drives/app",
        {
            "drive_id": "app",
            "path_on_host": GUEST_LEAN_AGENT,
            "is_root_device": False,
            "is_read_only": True,
        },
    )
    api(
        HTTPMethod.PUT,
        "/pmem/lean",
        {
            "id": "lean",
            "path_on_host": GUEST_LEAN,
            "root_device": False,
            "read_only": True,
        },
    )
    api(
        HTTPMethod.PUT,
        "/vsock",
        {
            "guest_cid": VSOCK_CID,
            "uds_path": GUEST_VSOCK_UDS,
        },
    )
    api(
        HTTPMethod.PUT,
        "/balloon",
        {
            "amount_mib": BALLOON_AMOUNT_MIB,
            "deflate_on_oom": BALLOON_DEFLATE_ON_OOM,
            "stats_polling_interval_s": BALLOON_STATS_INTERVAL_S,
        },
    )
    api(HTTPMethod.PUT, "/actions", {"action_type": "InstanceStart"})

    deadline = time.monotonic() + LEAN_AGENT_TIMEOUT_S
    request = f"CONNECT {LEAN_AGENT_PORT}\n".encode()
    while True:
        if deadline < time.monotonic():
            raise TimeoutError

        lean_agent = connected_unix_socket(VSOCK_SOCKET)
        lean_agent.sendall(request)
        response = lean_agent.makefile().readline()
        if response == "":
            time.sleep(LEAN_AGENT_DELAY_S)
            continue

        if response[:2] != "OK":
            print(response)
            raise BadVsockResponse

        lean_agent.close()
        break

    deadline = time.monotonic() + IDLE_TIMEOUT_S
    count_ticks = lambda: sum(utime + stime for utime, stime in fc_vcpu_times(vm.pid))
    t1 = count_ticks()
    while True:
        if deadline < time.monotonic():
            raise TimeoutError

        time.sleep(H1_WINDOW_S)
        t2 = count_ticks()
        if t2 - t1 <= H1_MAX_TICKS:
            break

        t1 = t2

    api(HTTPMethod.PATCH, "/vm", {"state": "Paused"})
    api(
        HTTPMethod.PUT,
        "/snapshot/create",
        {
            "snapshot_type": "Full",
            "snapshot_path": GUEST_SNAP_STATE,
            "mem_file_path": GUEST_SNAP_MEM,
        },
    )

finally:
    vm.terminate()
    try:
        vm.wait(TERMINATE_WAIT_S)
    except subprocess.TimeoutExpired:
        vm.kill()
        vm.wait()

shutil.rmtree(OUT_DIR_NEW, ignore_errors=True)
OUT_DIR_NEW.mkdir(parents=True)

for file in OUT_FILES:
    path = OUT_DIR_NEW / file
    (CHROOT / file).rename(path)
    os.chmod(path, OUT_MODE)
    os.chown(path, OUT_UID, OUT_GID)

shutil.rmtree(OUT_DIR_OLD, ignore_errors=True)
if OUT_DIR.exists():
    OUT_DIR.rename(OUT_DIR_OLD)

OUT_DIR_NEW.rename(OUT_DIR)
shutil.rmtree(OUT_DIR_OLD, ignore_errors=True)
shutil.rmtree(JAIL)
