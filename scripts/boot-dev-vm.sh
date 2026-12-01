#!/usr/bin/env bash
# Boot a numbered development microVM under the jailer: stage the jail, create
# the tap network, and launch Firecracker in the foreground (shows the guest
# console). Run scripts/setup-dev-vm.sh first. The VM is configured and started
# automatically through the API socket (configure_vm): machine-config, kernel,
# rootfs + app drives, the Lean image (as a drive or as pmem, see LEAN_DEV),
# network, vsock, metrics, balloon, then InstanceStart.
#
# Environment options (all optional):
#   MEM_SIZE_MIB=2048  VCPU_COUNT=2  NET=1  TRACK_DIRTY=false
#   LEAN_DEV=block     block: Lean image as a read-only virtio-block drive (E7 baseline)
#                      pmem:  Lean image as a read-only virtio-pmem device, mounted with
#                             DAX (shared between VMs, outside guest RAM; E9)
#   /opt/lean is mounted inside the guest by lean-mount.service (rootfs, built by
#   setup-dev-vm.sh): /dev/pmem0 with dax=always if present, otherwise the block drive
#   labelled "lean". It fails (and the agent does not start) if DAX cannot be enabled.
#
#   scripts/boot-dev-vm.sh <N>         # boot VM N (1-64); its network is torn down when it exits
#   scripts/boot-dev-vm.sh <N> down    # tear down VM N's network manually (e.g. after kill -9)
#
# Each VM N gets its own, non-overlapping resources, so several can run at once:
#   jailer id / uid:gid   vmN / 1000N:1000N  (e.g. vm2 runs as 10002)
#   tap device            tapN
#   /30 subnet            172.16.0.(4(N-1))/30   host .(4(N-1)+1), guest .(4(N-1)+2)
#   guest MAC             06:00:AC:10:00:<guest IP last octet, hex>  (the guest's
#                         fcnet service derives its IP from the MAC)
#   N=1 -> tap1, host 172.16.0.1, guest 172.16.0.2, MAC 06:00:AC:10:00:02
#   N=2 -> tap2, host 172.16.0.5, guest 172.16.0.6, MAC 06:00:AC:10:00:06
#
# Effects outside the repo (per VM N):
#   /srv/jailer/firecracker/vmN/   deleted and recreated each run (kernel, 1 GiB
#                                  rootfs copy, log, socket, pid, device nodes).
#                                  Left in place after exit so the guest's disk
#                                  can be inspected; wiped on the next run.
#                                  Also holds lean.ext4 and app.ext4, hard links to
#                                  the shared read-only images in /srv/jailer/shared/.
#   tapN                           created; removed on exit.
#   net.ipv4.ip_forward            set to 1; on exit, restored to 0 only if it
#                                  was 0 and no other VM's tap is still up.
#   iptables FORWARD               two rules allowing tapN <-> $HOST_IFACE only;
#                                  removed on exit.
#   iptables nat POSTROUTING       MASQUERADE for VM N's /30 out $HOST_IFACE;
#                                  removed on exit.
# Reads /usr/local/bin/{jailer,firecracker}
set -euo pipefail

usage() { echo "usage: $0 <N> [down]   (N = 1..64)" >&2; exit 1; }

# --- Variables ---------------------------------------------------------------
N="${1:-}"
[[ "$N" =~ ^[0-9]+$ ]] && (( N >= 1 && N <= 64 )) || usage
ACTION="${2:-up}"
[[ "$ACTION" == "up" || "$ACTION" == "down" ]] || usage

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="$REPO_DIR/.dev"

ID="vm$N"
JUID=$((10000 + N))
JGID=$((10000 + N))
JAILER="/usr/local/bin/jailer"
FIRECRACKER="/usr/local/bin/firecracker"
KERNEL="$OUT_DIR/vmlinux-6.18.62"
ROOTFS="$OUT_DIR/ubuntu-24.04.ext4"
# Shared read-only drive images. Both must be on the same filesystem as
# /srv/jailer/firecracker so they can be hard-linked into each chroot.
IMAGE_DIR="/srv/jailer/shared"
LEAN_IMAGE="$IMAGE_DIR/lean-4.36.0.ext4"   # built by setup-dev-vm.sh (lean stage)
APP_IMAGE="$IMAGE_DIR/app.ext4"            # installed by hand, root-owned 0444:
                                           #   sudo install -o root -g root -m 0444 <app.ext4> /srv/jailer/shared/app.ext4
JAIL_DIR="/srv/jailer/firecracker/$ID"
CHROOT="$JAIL_DIR/root"
API_SOCKET="$CHROOT/run/firecracker.socket"

# Guest configuration sent through the API (see configure_vm below).
LEAN_DEV="${LEAN_DEV:-block}"
case "$LEAN_DEV" in
    block) LEAN_MOUNT="guest mounts LABEL=lean ro (lean-mount.service)" ;;
    pmem)  LEAN_MOUNT="guest mounts /dev/pmem0 ro,dax=always (lean-mount.service)" ;;
    *)     echo "LEAN_DEV must be block or pmem (got '$LEAN_DEV')" >&2; exit 1 ;;
esac
KERNEL_BOOT_ARGS="console=ttyS0 reboot=k panic=1"
VCPU_COUNT="${VCPU_COUNT:-2}"
MEM_SIZE_MIB="${MEM_SIZE_MIB:-2048}"   # Firecracker's default (128) is too small for Lean (D19);
                                       # override for experiments: MEM_SIZE_MIB=768 scripts/boot-dev-vm.sh 1
NET="${NET:-1}"                        # NET=0: no network device (no SSH); simpler snapshot restores
TRACK_DIRTY="${TRACK_DIRTY:-false}"    # true: KVM dirty-page tracking, so Diff snapshots hold only pages
                                       # written since the last snapshot (costs some CPU while running)
VSOCK_CID=3
VSOCK_UDS="/run/app.socket" # inside the chroot; host side: $CHROOT/run/app.socket
METRICS_PATH="/metrics.json" # inside the chroot; JSON lines, one per flush (every 60 s or on FlushMetrics)

# Network: VM N owns the /30 starting at 172.16.0.(4(N-1)).
BASE=$((4 * (N - 1)))
TAP_DEV="tap$N"
TAP_IP="172.16.0.$((BASE + 1))"
GUEST_IP="172.16.0.$((BASE + 2))"
GUEST_MAC="$(printf '06:00:AC:10:00:%02X' $((BASE + 2)))"
MASK_SHORT="/30"
GUEST_NET="172.16.0.$BASE/30"
HOST_IFACE=$(ip -j route list default | jq -r '.[0].dev // empty')

if [[ -z "$HOST_IFACE" && "$NET" != "0" ]]; then
    echo "No default route found; can't pick a host interface for NAT" >&2
    exit 1
fi

# --- Network rules + teardown ------------------------------------------------
FWD_OUT=(-i "$TAP_DEV" -o "$HOST_IFACE" -j ACCEPT)
FWD_IN=(-i "$HOST_IFACE" -o "$TAP_DEV" -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT)
NAT=(-s "$GUEST_NET" -o "$HOST_IFACE" -j MASQUERADE)

# ensure_rule/delete_rule -t <table> <chain> <rule...>
# ensure_rule adds the rule only if it isn't already present, so reruns don't duplicate it.
ensure_rule() {
    local t=("${@:1:3}") r=("${@:4}")
    sudo iptables "${t[@]:0:2}" -C "${t[2]}" "${r[@]}" 2>/dev/null \
        || sudo iptables "${t[@]:0:2}" -A "${t[2]}" "${r[@]}"
}
delete_rule() {
    local t=("${@:1:3}") r=("${@:4}")
    sudo iptables "${t[@]:0:2}" -D "${t[2]}" "${r[@]}" 2>/dev/null || true
}

# Are any other VMs' tap devices (tap<number>) still present?
other_taps_up() {
    ip -o link show type tun 2>/dev/null \
        | awk -F': ' '{print $2}' | cut -d@ -f1 \
        | grep -Ex 'tap[0-9]+' | grep -vx "$TAP_DEV" -q
}

PREV_IP_FORWARD=""
teardown() {
    echo "Tearing down network for $ID ($TAP_DEV)"
    delete_rule -t nat    POSTROUTING "${NAT[@]}"
    delete_rule -t filter FORWARD     "${FWD_OUT[@]}"
    delete_rule -t filter FORWARD     "${FWD_IN[@]}"
    sudo ip link del "$TAP_DEV" 2>/dev/null || true
    # Other VMs may still need forwarding, so only switch it off when we were
    # the ones who turned it on and nobody else is left.
    if [[ "$PREV_IP_FORWARD" == "0" ]] && ! other_taps_up; then
        sudo sysctl -qw net.ipv4.ip_forward=0
    fi
}

if [[ "$ACTION" == "down" ]]; then
    teardown
    exit 0
fi

for f in "$JAILER" "$FIRECRACKER" "$KERNEL" "$ROOTFS" "$LEAN_IMAGE" "$APP_IMAGE"; do
    [[ -f "$f" ]] || { echo "Missing: $f (run scripts/setup-dev-vm.sh)" >&2; exit 1; }
done

# Refuse to clobber a VM that's already running with this number.
# The jailer execs into firecracker, whose command line has --id=vmN.
if pgrep -f -- "--id[ =]$ID( |$)" >/dev/null; then
    echo "$ID appears to be running already (--id $ID); pick another N" >&2
    exit 1
fi

# --- Stage the chroot --------------------------------------------------------
echo "Staging jail at $CHROOT"
sudo rm -rf "$JAIL_DIR"
sudo mkdir -p "$CHROOT/run"
sudo cp --reflink=auto "$KERNEL" "$CHROOT/vmlinux"
sudo cp --reflink=auto "$ROOTFS" "$CHROOT/rootfs.ext4"
# Read-only shared images: hard links (same filesystem as the chroot, no copy).
# Deleting the chroot only removes the links, not the shared images. Never
# chown/chmod them: each link shares its image's inode (root-owned 0444).
# Attach them before InstanceStart:
#   PUT /drives/lean {"drive_id":"lean","path_on_host":"/lean.ext4","is_root_device":false,"is_read_only":true}
#   PUT /drives/app  {"drive_id":"app","path_on_host":"/app.ext4","is_root_device":false,"is_read_only":true}
sudo ln "$LEAN_IMAGE" "$CHROOT/lean.ext4"
sudo ln "$APP_IMAGE"  "$CHROOT/app.ext4"
sudo touch "$CHROOT/firecracker.log" "$CHROOT$METRICS_PATH"
sudo chown "$JUID:$JGID" "$CHROOT/rootfs.ext4" "$CHROOT/firecracker.log" "$CHROOT$METRICS_PATH" "$CHROOT/run"

# --- Tap device + NAT --------------------------------------------------------
# Skipped entirely with NET=0: no tap, no ip_forward, no iptables rules, as in
# production (D27). Registered before any change, so a failure part-way through
# is also undone.
if [[ "$NET" != "0" ]]; then
    PREV_IP_FORWARD="$(cat /proc/sys/net/ipv4/ip_forward)"
    trap teardown EXIT

    echo "Setting up $TAP_DEV ($TAP_IP$MASK_SHORT)"
    sudo ip link del "$TAP_DEV" 2>/dev/null || true
    sudo ip tuntap add dev "$TAP_DEV" mode tap user "$JUID" group "$JGID"
    sudo ip addr add "${TAP_IP}${MASK_SHORT}" dev "$TAP_DEV"
    sudo ip link set dev "$TAP_DEV" up

    sudo sysctl -qw net.ipv4.ip_forward=1
    echo "Forwarding + NAT for $GUEST_NET via $HOST_IFACE"
    ensure_rule -t filter FORWARD     "${FWD_OUT[@]}"
    ensure_rule -t filter FORWARD     "${FWD_IN[@]}"
    ensure_rule -t nat    POSTROUTING "${NAT[@]}"
fi

# --- Configure + start the VM through the API --------------------------------
# Runs in the background while the jailer holds the foreground (guest console).
# Paths in the API bodies are inside the chroot (Firecracker is chroot'ed there).

# api <path> <json>: PUT one request; print Firecracker's error body on failure.
api() {
    local path="$1" body="$2"
    if ! sudo curl -sS --fail-with-body -X PUT --unix-socket "$API_SOCKET" \
            -H 'Content-Type: application/json' --data "$body" \
            "http://localhost$path"; then
        echo >&2
        echo "API PUT $path failed" >&2
        return 1
    fi
}

configure_vm() {
    # Wait for Firecracker to create its API socket.
    local i
    for (( i = 0; i < 100; i++ )); do
        sudo test -S "$API_SOCKET" && break
        sleep 0.1
    done
    sudo test -S "$API_SOCKET" || { echo "API socket never appeared: $API_SOCKET" >&2; return 1; }

    api /machine-config "{\"vcpu_count\": $VCPU_COUNT, \"mem_size_mib\": $MEM_SIZE_MIB, \"track_dirty_pages\": $TRACK_DIRTY}" &&
    api /boot-source "{\"kernel_image_path\": \"/vmlinux\", \"boot_args\": \"$KERNEL_BOOT_ARGS\"}" &&
    api /drives/rootfs '{"drive_id": "rootfs", "path_on_host": "/rootfs.ext4", "is_root_device": true, "is_read_only": false}' &&
    api /drives/app    '{"drive_id": "app", "path_on_host": "/app.ext4", "is_root_device": false, "is_read_only": true}' &&
    if [[ "$LEAN_DEV" == "pmem" ]]; then
        # Read-only, MAP_SHARED host mapping of the same file in every VM (E9).
        api /pmem/lean '{"id": "lean", "path_on_host": "/lean.ext4", "root_device": false, "read_only": true}'
    else
        api /drives/lean '{"drive_id": "lean", "path_on_host": "/lean.ext4", "is_root_device": false, "is_read_only": true}'
    fi &&
    { [[ "$NET" == "0" ]] || api /network-interfaces/net1 "{\"iface_id\": \"net1\", \"guest_mac\": \"$GUEST_MAC\", \"host_dev_name\": \"$TAP_DEV\"}"; } &&
    api /vsock "{\"guest_cid\": $VSOCK_CID, \"uds_path\": \"$VSOCK_UDS\"}" &&
    api /metrics "{\"metrics_path\": \"$METRICS_PATH\"}" &&
    # Balloon with no inflation, only for guest memory statistics (GET /balloon/statistics, every 1 s).
    api /balloon '{"amount_mib": 0, "deflate_on_oom": true, "stats_polling_interval_s": 1}' &&
    api /actions '{"action_type": "InstanceStart"}'
}

# If configuration fails, stop Firecracker so the script exits and tears down.
( configure_vm || sudo pkill -f -- "--id[ =]$ID( |$)" ) &

# --- Launch the jailer (foreground; shows the guest console) -----------------
cat <<EOF
Launching $ID as uid $JUID (configured and started automatically)
  API socket:  $API_SOCKET
  vsock:       $CHROOT$VSOCK_UDS  (guest CID $VSOCK_CID; host connects with "CONNECT <port>")
  machine:     $VCPU_COUNT vCPU, $MEM_SIZE_MIB MiB, track_dirty_pages=$TRACK_DIRTY, network=$NET
  lean image:  $LEAN_DEV  ($LEAN_MOUNT)
EOF
if [[ "$NET" != "0" ]]; then
    echo "  tap device:  $TAP_DEV (host $TAP_IP)"
    echo "  guest MAC:   $GUEST_MAC  -> guest IP $GUEST_IP"
fi
sudo "$JAILER" --id "$ID" --exec-file "$FIRECRACKER" \
    --uid "$JUID" --gid "$JGID" --cgroup-version 2 \
    -- --enable-pci
