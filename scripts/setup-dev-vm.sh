#!/usr/bin/env bash
# Set up everything needed to boot the *development* Firecracker microVM.
#
#   scripts/setup-dev-vm.sh    # runs every stage: check, fetch, install, lean, build, shared
#
# Every stage is safe to re-run: verified downloads are skipped, installed
# binaries are only replaced if their hash differs, and the SSH key is never
# regenerated once it exists.
#
# DEV ONLY: the kernel and rootfs are Firecracker's CI demo artifacts, and the
# SSH key is a throwaway root key baked into the image. Not for production.
#
# Writes outside the repo:
#   /usr/local/bin/{firecracker,jailer}  installed root-owned (install stage).
#                                        Undo: sudo rm /usr/local/bin/{firecracker,jailer}
#   /srv/jailer/shared/lean-<ver>.ext4   read-only Lean toolchain image, root-owned
#   /srv/jailer/shared/lean.ext4         hard link to the pinned lean-<ver>.ext4
#   /srv/jailer/shared/vmlinux           guest kernel, root 0444 (shared stage)
#   /srv/jailer/shared/rootfs.ext4       guest rootfs, root 0444 (shared stage). Only
#                                        ever copied into a jail, never linked: the
#                                        VM writes to its root filesystem.
#                                        0444 (lean stage). Shared by every VM:
#                                        hard-link it into each jailer chroot (same
#                                        filesystem as /srv/jailer/firecracker).
#                                        Never chown/chmod the links: they share
#                                        this inode. Undo: sudo rm -r /srv/jailer/shared
#                                        The same folder holds app.ext4 (the agent
#                                        image), installed by hand, not by this script:
#                                          sudo install -o root -g root -m 0444 \
#                                            <app.ext4> /srv/jailer/shared/app.ext4
#   $TMPDIR (mktemp -d)                  scratch space for fetch and build;
#                                        removed when the stage finishes.
# Everything else goes under .dev/ (gitignored).
set -euo pipefail

# --- Pinned versions ---------------------------------------------------------
ARCH="x86_64"

FC_VERSION="v1.18.0"
# Hashes of the extracted binaries, from the release's own SHA256SUMS.
FIRECRACKER_SHA256="b33f46cd6d88834cf6a4f8d184f08f219809c636236bffd286d233a60602a2ba"
JAILER_SHA256="ddadbaa15b5c942271a83b7040ca7259c8ccf92a9e08d44cce0b86fa407ba460"

# Firecracker CI artifacts bucket. CI_PREFIX is the dated folder the kernel and
# rootfs are taken from. To bump: pick a newer folder, download once, confirm
# the VM boots, then update CI_PREFIX and both hashes below in the same commit.
S3="https://s3.amazonaws.com/spec.ccfc.min"
CI_PREFIX="${CI_PREFIX:-firecracker-ci/20261111-778a26c0594c-0/}"
KERNEL_NAME="vmlinux-6.18.62"
KERNEL_SHA256="0ee1eb9074bfe4d90b3a6c0d3ea9c7c7b8c7563e69796fd73e7801db83a67b9f"
UBUNTU_VERSION="24.04"
SQUASHFS_SHA256="f84ec1241d88414f43c417319fbaa31751d1cf4298f127b004c0bee8d95885c8"

ROOTFS_SIZE="${ROOTFS_SIZE:-1G}"
INSTALL_DIR="/usr/local/bin"

# Lean toolchain from the official release; hash is the release asset digest.
LEAN_VERSION="4.36.0"
LEAN_TARBALL_NAME="lean-$LEAN_VERSION-linux.tar.zst"
LEAN_URL="https://github.com/leanprover/lean4/releases/download/v$LEAN_VERSION/$LEAN_TARBALL_NAME"
LEAN_SHA256="2b7ab1ed8b92d2e6abfaf41344823b510064dbc9c0260cac73eb496ab2dea6eb"
# Must be on the same filesystem as /srv/jailer/firecracker so it can be hard-linked.
LEAN_IMAGE_DIR="/srv/jailer/shared"

# --- Paths -------------------------------------------------------------------
REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="$REPO_DIR/.dev"
CACHE_DIR="$OUT_DIR/cache"

KERNEL="$OUT_DIR/$KERNEL_NAME"
SQUASHFS="$CACHE_DIR/ubuntu-$UBUNTU_VERSION.squashfs"
ROOTFS="$OUT_DIR/ubuntu-$UBUNTU_VERSION.ext4"
SSH_KEY="$OUT_DIR/id_ed25519"
LEAN_TARBALL="$CACHE_DIR/$LEAN_TARBALL_NAME"
LEAN_IMAGE="$LEAN_IMAGE_DIR/lean-$LEAN_VERSION.ext4"
# Stable name for the pinned image: the base snapshot script and the orchestrator
# only use this, so a version bump touches this script alone (trail entry 86).
LEAN_STABLE="$LEAN_IMAGE_DIR/lean.ext4"

log()  { printf '%s\n' "$*"; }
die()  { printf 'ERROR: %s\n' "$*" >&2; exit 1; }

# Scratch dirs, removed on success by each stage and on any exit (including
# failures) by the trap. BUILD_WORK holds root-owned files, hence sudo.
FETCH_WORK=""
BUILD_WORK=""
cleanup() {
    if [[ -n "$FETCH_WORK" ]]; then rm -rf "$FETCH_WORK"; FETCH_WORK=""; fi
    if [[ -n "$BUILD_WORK" ]]; then sudo rm -rf "$BUILD_WORK"; BUILD_WORK=""; fi
}
trap cleanup EXIT

# sha_ok <file> <expected-sha256>
sha_ok() { [[ -f "$1" ]] && echo "$2  $1" | sha256sum -c --status -; }

# download <url> <dest> <sha256>: skip if already verified, else download to a
# temp file, verify, then move into place.
download() {
    local url="$1" dest="$2" sha="$3"
    if sha_ok "$dest" "$sha"; then
        log "Already have $(basename "$dest") (checksum OK)"
        return
    fi
    log "Downloading $url"
    mkdir -p "$(dirname "$dest")"
    curl -fSL --retry 3 "$url" -o "$dest.part"
    echo "$sha  $dest.part" | sha256sum -c --status - \
        || { rm -f "$dest.part"; die "checksum mismatch for $url"; }
    mv "$dest.part" "$dest"
}

# --- Stage 1: check ----------------------------------------------------------
stage_check() {
    log "Checking host"
    [[ "$(uname -m)" == "$ARCH" ]] || die "host arch is $(uname -m), expected $ARCH"
    [[ -c /dev/kvm ]] || die "/dev/kvm not found (is the kvm module loaded?)"

    local missing=()
    for cmd in curl tar zstd sha256sum unsquashfs mkfs.ext4 e2fsck ssh-keygen ip iptables jq sudo; do
        command -v "$cmd" >/dev/null || missing+=("$cmd")
    done
    (( ${#missing[@]} == 0 )) || die "missing tools: ${missing[*]}"

    # The jailer runs as root and creates its own /dev/kvm node, so the
    # invoking user doesn't need direct /dev/kvm access. Just report it.
    if [[ -r /dev/kvm && -w /dev/kvm ]]; then
        log "/dev/kvm: OK"
    else
        log "/dev/kvm: not accessible as $USER (fine when using the jailer)"
    fi
    log "Host checks passed"
}

# --- Stage 2: fetch ----------------------------------------------------------
stage_fetch() {
    log "Fetching pinned artifacts into $OUT_DIR"

    local fc_ok=1
    sha_ok "$CACHE_DIR/firecracker" "$FIRECRACKER_SHA256" || fc_ok=0
    sha_ok "$CACHE_DIR/jailer"      "$JAILER_SHA256"      || fc_ok=0
    if (( fc_ok )); then
        log "Already have firecracker + jailer $FC_VERSION (checksums OK)"
    else
        FETCH_WORK="$(mktemp -d)"
        local tgz="firecracker-$FC_VERSION-$ARCH.tgz"
        log "Downloading Firecracker $FC_VERSION"
        curl -fSL --retry 3 \
            "https://github.com/firecracker-microvm/firecracker/releases/download/$FC_VERSION/$tgz" \
            -o "$FETCH_WORK/$tgz"
        tar -xzf "$FETCH_WORK/$tgz" -C "$FETCH_WORK"
        local rel="$FETCH_WORK/release-$FC_VERSION-$ARCH"
        echo "$FIRECRACKER_SHA256  $rel/firecracker-$FC_VERSION-$ARCH" | sha256sum -c --status - \
            || die "firecracker checksum mismatch"
        echo "$JAILER_SHA256  $rel/jailer-$FC_VERSION-$ARCH" | sha256sum -c --status - \
            || die "jailer checksum mismatch"
        mkdir -p "$CACHE_DIR"
        mv "$rel/firecracker-$FC_VERSION-$ARCH" "$CACHE_DIR/firecracker"
        mv "$rel/jailer-$FC_VERSION-$ARCH"      "$CACHE_DIR/jailer"
        cleanup
    fi

    if ! sha_ok "$KERNEL" "$KERNEL_SHA256" || ! sha_ok "$SQUASHFS" "$SQUASHFS_SHA256"; then
        [[ -n "$CI_PREFIX" ]] || die "CI_PREFIX is not set; can't download kernel/rootfs (see top of script)"
    fi
    download "$S3/${CI_PREFIX}${ARCH}/$KERNEL_NAME" "$KERNEL" "$KERNEL_SHA256"
    download "$S3/${CI_PREFIX}${ARCH}/ubuntu-$UBUNTU_VERSION.squashfs" "$SQUASHFS" "$SQUASHFS_SHA256"
    download "$LEAN_URL" "$LEAN_TARBALL" "$LEAN_SHA256"
}

# --- Stage 3: install --------------------------------------------------------
install_bin() {
    local src="$1" name="$2" sha="$3"
    if sha_ok "$INSTALL_DIR/$name" "$sha"; then
        log "$INSTALL_DIR/$name already at $FC_VERSION"
        return
    fi
    sha_ok "$src" "$sha" || die "$src missing or wrong checksum (the fetch stage should have downloaded it)"
    log "Installing $INSTALL_DIR/$name"
    sudo install -o root -g root -m 0755 "$src" "$INSTALL_DIR/$name"
}

stage_install() {
    # The jailer docs require the exec-file path to be root-owned and not
    # writable by others, and firecracker + jailer to be the same version.
    install_bin "$CACHE_DIR/firecracker" firecracker "$FIRECRACKER_SHA256"
    install_bin "$CACHE_DIR/jailer"      jailer      "$JAILER_SHA256"
}

# --- Stage 4: lean -----------------------------------------------------------
# Build a read-only ext4 image (label "lean") whose root holds the toolchain's
# bin/ and lib/ side by side; the guest mounts it at /opt/lean.
# Point lean.ext4 at the pinned image with a hard link (same inode, same 0444
# root). ln -f replaces an older link; running VMs keep the inode they linked.
link_lean_stable() {
    sudo ln -f "$LEAN_IMAGE" "$LEAN_STABLE"
    log "Stable name: $LEAN_STABLE -> lean-$LEAN_VERSION.ext4"
}

stage_lean() {
    sha_ok "$LEAN_TARBALL" "$LEAN_SHA256" || die "$LEAN_TARBALL missing or wrong checksum (the fetch stage should have downloaded it)"
    if [[ -f "$LEAN_IMAGE" ]]; then
        log "Lean image $LEAN_IMAGE already exists"
        link_lean_stable
        return
    fi

    log "Building Lean $LEAN_VERSION image"
    BUILD_WORK="$(mktemp -d)"
    # Extract as root without the archive's owners, so every file is root-owned.
    sudo tar --zstd -xf "$LEAN_TARBALL" -C "$BUILD_WORK" --no-same-owner
    # The archive has one top-level directory; its contents become the image root.
    local top
    top="$(sudo find "$BUILD_WORK" -mindepth 1 -maxdepth 1 -type d)"
    [[ -n "$top" && $(wc -l <<<"$top") -eq 1 && -x "$top/bin/lean" ]] \
        || die "unexpected tarball layout (want one top-level dir containing bin/lean)"

    # Size: contents + 10% + 64 MiB for ext4 metadata.
    local bytes size_mib
    bytes="$(sudo du -sb "$top" | cut -f1)"
    size_mib=$(( bytes * 11 / 10 / 1048576 + 64 ))
    truncate -s "${size_mib}M" "$BUILD_WORK/lean.ext4"
    sudo mkfs.ext4 -q -F -L lean -d "$top" "$BUILD_WORK/lean.ext4"
    sudo e2fsck -fn "$BUILD_WORK/lean.ext4" >/dev/null 2>&1 || die "Lean image failed e2fsck"

    # 0444 root: readable by every jailer uid, writable by nobody.
    sudo install -d -o root -g root -m 0755 "$LEAN_IMAGE_DIR"
    sudo install -o root -g root -m 0444 "$BUILD_WORK/lean.ext4" "$LEAN_IMAGE"
    cleanup
    log "Lean image installed: $LEAN_IMAGE (${size_mib} MiB)"
    link_lean_stable
}

# --- Stage 5: build ----------------------------------------------------------
stage_build() {
    sha_ok "$SQUASHFS" "$SQUASHFS_SHA256" || die "$SQUASHFS missing or wrong checksum (the fetch stage should have downloaded it)"

    if [[ -f "$SSH_KEY" ]]; then
        log "Reusing SSH key $SSH_KEY"
    else
        log "Generating dev SSH key $SSH_KEY"
        ssh-keygen -q -t ed25519 -f "$SSH_KEY" -N "" -C "abelia-dev-vm"
    fi

    # Also rebuild when this script changes: fstab and units are defined here.
    if [[ -f "$ROOTFS" && "$ROOTFS" -nt "$SQUASHFS" && "$ROOTFS" -nt "$SSH_KEY.pub" \
          && "$ROOTFS" -nt "${BASH_SOURCE[0]}" ]]; then
        log "Rootfs $ROOTFS is up to date"
        return
    fi

    log "Building $ROOTFS ($ROOTFS_SIZE)"
    BUILD_WORK="$(mktemp -d)"
    # Extract as root so file ownership in the image is preserved.
    sudo unsquashfs -q -no-progress -d "$BUILD_WORK/root" "$SQUASHFS"

    sudo install -d -o root -g root -m 0700 "$BUILD_WORK/root/root/.ssh"
    sudo install -o root -g root -m 0600 "$SSH_KEY.pub" "$BUILD_WORK/root/root/.ssh/authorized_keys"

    sudo install -d -o root -g root -m 0755 "$BUILD_WORK/root/opt/app"
    sudo install -d -o root -g root -m 0755 "$BUILD_WORK/root/opt/lean"
    # /opt/lean is NOT in fstab: lean-mount.service (below) mounts it, because the
    # image (label "lean") is attached either as a block drive or as virtio-pmem,
    # and only the pmem mode mounts with DAX. (systemd.mount-extra on the kernel
    # command line was tried first and silently dropped dax=always; see the docs.)
    sudo tee "$BUILD_WORK/root/etc/fstab" > /dev/null <<'EOF'
LABEL=app  /opt/app  ext4 ro,nofail 0 0
EOF

    # Lean reserves 1 GiB of address space in one request at startup. With the
    # default heuristic overcommit (mode 0) the guest kernel refuses that in VMs
    # with less than ~1.5 GiB of RAM ("failed to create thread"). Mode 1 always
    # grants reservations; real exhaustion is handled by the OOM killer instead.
    # See docs/lean-agent-decisions:0.1.0.md, E7 finding 5.
    sudo install -d -o root -g root -m 0755 "$BUILD_WORK/root/etc/sysctl.d"
    echo "vm.overcommit_memory = 1" | sudo tee "$BUILD_WORK/root/etc/sysctl.d/90-overcommit.conf" > /dev/null

    # Mount the Lean image at /opt/lean: /dev/pmem0 with DAX if a pmem device is
    # attached (boot-dev-vm.sh LEAN_DEV=pmem), otherwise the block drive labelled
    # "lean". Fails loudly (and app.service with it) if DAX cannot be enabled, so a
    # pmem run can never silently fall back to the guest page cache.
    sudo install -d -o root -g root -m 0755 "$BUILD_WORK/root/usr/local/sbin"
    sudo tee "$BUILD_WORK/root/usr/local/sbin/mount-lean" > /dev/null <<'EOF'
#!/bin/sh
set -eu
if mountpoint -q /opt/lean; then
    echo "mount-lean: /opt/lean already mounted: $(findmnt -no SOURCE,OPTIONS /opt/lean)"
    exit 0
fi
i=0
while [ "$i" -lt 100 ]; do
    if [ -b /dev/pmem0 ]; then
        mount -t ext4 -o ro,dax=always /dev/pmem0 /opt/lean
        if ! findmnt -no OPTIONS /opt/lean | grep -q 'dax=always'; then
            echo "mount-lean: /dev/pmem0 mounted but dax=always is not active: $(findmnt -no OPTIONS /opt/lean)" >&2
            umount /opt/lean
            exit 1
        fi
        echo "mount-lean: /dev/pmem0 -> /opt/lean ($(findmnt -no OPTIONS /opt/lean))"
        exit 0
    fi
    dev=$(blkid -L lean 2>/dev/null || true)
    if [ -n "$dev" ]; then
        mount -t ext4 -o ro "$dev" /opt/lean
        echo "mount-lean: $dev -> /opt/lean ($(findmnt -no OPTIONS /opt/lean))"
        exit 0
    fi
    i=$((i + 1))
    sleep 0.1
done
echo "mount-lean: no Lean image found (neither /dev/pmem0 nor a filesystem labelled lean)" >&2
exit 1
EOF
    sudo chmod 0755 "$BUILD_WORK/root/usr/local/sbin/mount-lean"

    sudo tee "$BUILD_WORK/root/etc/systemd/system/lean-mount.service" > /dev/null <<'EOF'
[Unit]
Description=Mount the Lean toolchain image at /opt/lean (pmem + DAX, or block)
After=systemd-udevd.service
Before=app.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/sbin/mount-lean
ExecStop=/bin/umount /opt/lean

[Install]
WantedBy=multi-user.target
EOF
	sudo ln -s ../lean-mount.service "$BUILD_WORK/root/etc/systemd/system/multi-user.target.wants/lean-mount.service"

    # lean-agent spawns `lean --server` via PATH, so the toolchain's bin/ must be
    # on it (systemd's default PATH doesn't include /opt/lean/bin).
    sudo tee "$BUILD_WORK/root/etc/systemd/system/app.service" > /dev/null <<'EOF'
[Unit]
RequiresMountsFor=/opt/app
Requires=lean-mount.service
After=lean-mount.service

[Service]
Environment=PATH=/opt/lean/bin:/usr/local/bin:/usr/bin:/bin
ExecStart=/opt/app/lean-agent 5000

[Install]
WantedBy=multi-user.target
EOF
	sudo ln -s ../app.service "$BUILD_WORK/root/etc/systemd/system/multi-user.target.wants/app.service"

    truncate -s "$ROOTFS_SIZE" "$ROOTFS.part"
    sudo mkfs.ext4 -q -F -d "$BUILD_WORK/root" "$ROOTFS.part"
    sudo chown "$(id -u):$(id -g)" "$ROOTFS.part"
    e2fsck -fn "$ROOTFS.part" >/dev/null 2>&1 || { rm -f "$ROOTFS.part"; die "built rootfs failed e2fsck"; }
    mv "$ROOTFS.part" "$ROOTFS"
    cleanup
    log "Rootfs built"
}

# --- Stage 6: shared ---------------------------------------------------------
# Install the kernel and rootfs where the base snapshot script (and production
# hosts, which have no repo checkout) find them (trail entry 88). Replaced only
# when the content differs.
install_shared() {
    local src="$1" dest="$2"
    if sudo cmp -s "$src" "$dest" 2>/dev/null; then
        log "$dest is up to date"
        return
    fi
    log "Installing $dest"
    sudo install -o root -g root -m 0444 "$src" "$dest"
}

stage_shared() {
    sudo install -d -o root -g root -m 0755 "$LEAN_IMAGE_DIR"
    install_shared "$KERNEL" "$LEAN_IMAGE_DIR/vmlinux"
    install_shared "$ROOTFS" "$LEAN_IMAGE_DIR/rootfs.ext4"
}

# --- Main --------------------------------------------------------------------
main() {
    (( $# == 0 )) || die "takes no arguments (it always runs every stage)"
    stage_check
    stage_fetch
    stage_install
    stage_lean
    stage_build
    stage_shared
    echo
    log "Done. Kernel:  $KERNEL"
    log "      Rootfs:  $ROOTFS"
    log "      Lean:    $LEAN_IMAGE (stable name $LEAN_STABLE)"
    log "      Shared:  $LEAN_IMAGE_DIR/vmlinux, $LEAN_IMAGE_DIR/rootfs.ext4"
    log "      SSH key: $SSH_KEY"
    log "      Binaries: $INSTALL_DIR/firecracker, $INSTALL_DIR/jailer"
}

main "$@"
