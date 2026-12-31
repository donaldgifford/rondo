#!/usr/bin/env bash
# Build a minimal initramfs for rondo-demo-vmm using the host kernel and busybox.
#
# Usage:
#   ./build.sh              # build initramfs, symlink host kernel
#
# The host kernel and a static busybox are found where the distribution keeps
# them:
#   Debian/Ubuntu  /boot/vmlinuz-*, busybox-static (apt install busybox-static)
#   NixOS          /run/current-system/kernel, pkgsStatic.busybox built with nix
# Set KERNEL, BUSYBOX or MODULES_DIR to use something else.
#
# Output:
#   out/bzImage            — symlink to host kernel
#   out/initramfs.cpio     — minimal initramfs with workload

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT_DIR="${SCRIPT_DIR}/out"
ROOTFS="${SCRIPT_DIR}/build/rootfs"

# ── Find the kernel and its modules ──────────────────────────────────
KERNEL="${KERNEL:-}"
MODULES_DIR="${MODULES_DIR:-}"
if [ -z "${KERNEL}" ]; then
    # shellcheck disable=SC2012 # kernel image names have no odd characters
    KERNEL="$(ls /boot/vmlinuz-* 2>/dev/null | sort -V | tail -1 || true)"
    if [ -n "${KERNEL}" ] && [ -z "${MODULES_DIR}" ]; then
        MODULES_DIR="/lib/modules/$(basename "${KERNEL}" | sed 's/vmlinuz-//')"
    fi
fi
if [ -z "${KERNEL}" ] && [ -e /run/current-system/kernel ]; then
    KERNEL="$(readlink -f /run/current-system/kernel)"
    if [ -z "${MODULES_DIR}" ]; then
        MODULES_DIR="$(find -L /run/current-system/kernel-modules/lib/modules \
            -mindepth 1 -maxdepth 1 -type d 2>/dev/null | head -1)"
    fi
fi

# ── Find a static busybox (no dynamic linker in the initramfs) ───────
BUSYBOX="${BUSYBOX:-}"
if [ -z "${BUSYBOX}" ]; then
    if [ -x /bin/busybox-static ]; then
        BUSYBOX=/bin/busybox-static
    elif [ -x /usr/bin/busybox-static ]; then
        BUSYBOX=/usr/bin/busybox-static
    elif command -v busybox >/dev/null 2>&1; then
        BUSYBOX="$(command -v busybox)"
    elif command -v nix >/dev/null 2>&1; then
        echo "building a static busybox with nix..."
        BUSYBOX="$(nix build --no-link --print-out-paths 'nixpkgs#pkgsStatic.busybox')/bin/busybox"
    fi
fi

if [ -z "${KERNEL}" ] || [ ! -r "${KERNEL}" ]; then
    echo "error: no kernel found in /boot/vmlinuz-* or /run/current-system/kernel; set KERNEL" >&2
    exit 1
fi
if [ -z "${BUSYBOX}" ] || [ ! -x "${BUSYBOX}" ]; then
    echo "error: busybox not found; install busybox-static or set BUSYBOX" >&2
    exit 1
fi

mkdir -p "${OUT_DIR}"

# ── Kernel — just symlink the host's ─────────────────────────────────
ln -sf "${KERNEL}" "${OUT_DIR}/bzImage"
echo "kernel: ${KERNEL}"

# ── Initramfs ────────────────────────────────────────────────────────
echo "building initramfs..."
rm -rf "${ROOTFS}"
mkdir -p "${ROOTFS}"/{bin,sbin,etc,proc,sys,dev,tmp}

cp "${BUSYBOX}" "${ROOTFS}/bin/busybox"
chmod u+w "${ROOTFS}/bin/busybox" # a copy out of the nix store is read-only
for cmd in sh ash cat echo ls mkdir mount umount sleep date \
           dmesg poweroff reboot dd; do
    ln -sf busybox "${ROOTFS}/bin/${cmd}"
done

cp "${SCRIPT_DIR}/init"        "${ROOTFS}/init"
cp "${SCRIPT_DIR}/workload.sh" "${ROOTFS}/workload.sh"
chmod +x "${ROOTFS}/init" "${ROOTFS}/workload.sh"

# ── Virtio kernel modules (for virtio-blk support) ──────────────────
# Copy and decompress virtio modules so the guest can load them with insmod.
# If modules are built-in to the kernel, these won't exist and that's fine.
mkdir -p "${ROOTFS}/lib/modules"
for mod in virtio virtio_ring virtio_mmio virtio_blk; do
    modpath=""
    if [ -n "${MODULES_DIR}" ]; then
        modpath="$(find -L "${MODULES_DIR}" -name "${mod}.ko*" 2>/dev/null | head -1)"
    fi
    if [ -n "${modpath}" ]; then
        case "${modpath}" in
            *.zst) zstd -d -q "${modpath}" -o "${ROOTFS}/lib/modules/${mod}.ko" 2>/dev/null ;;
            *.xz)  xz -d -c "${modpath}" > "${ROOTFS}/lib/modules/${mod}.ko" 2>/dev/null ;;
            *.gz)  gzip -d -c "${modpath}" > "${ROOTFS}/lib/modules/${mod}.ko" 2>/dev/null ;;
            *)     cp "${modpath}" "${ROOTFS}/lib/modules/${mod}.ko" ;;
        esac
        echo "  module: ${mod} (from ${modpath})"
    fi
done

# Add insmod symlink if not already present
ln -sf busybox "${ROOTFS}/bin/insmod" 2>/dev/null || true

cd "${ROOTFS}"
# Sort entries for reproducibility; use --quiet to suppress byte count.
# Using uncompressed cpio — kernel handles it natively without decompressor.
find . -print0 | sort -z | cpio --null -o -H newc --quiet > "${OUT_DIR}/initramfs.cpio"

echo "initramfs: ${OUT_DIR}/initramfs.cpio"
echo ""
echo "Run with:"
echo "  cargo run -p rondo-demo-vmm -- \\"
echo "    --kernel ${OUT_DIR}/bzImage \\"
echo "    --initramfs ${OUT_DIR}/initramfs.cpio"
