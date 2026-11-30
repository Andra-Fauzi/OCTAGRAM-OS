#!/usr/bin/env bash
# Install OCTAGRAM-OS to a SATA disk, a USB flash drive, or a loop-backed disk
# image (UEFI/GPT + EXT2 root).
# Usage: sudo ./tools/install-disk.sh [options] /dev/sdX|/dev/loopN [path/to/kernel]
#   --toolchain DIR   install a bootstrapped native toolchain into /toolchain
#                     (build/toolchain/octagram-toolchain from
#                     tools/bootstrap_rustc_octagram.sh)
#   --kernel FILE     kernel image to install (same as the second positional)
set -Eeuo pipefail

DISK=""
KERNEL="kernel/kernel"
TOOLCHAIN="${OCTAGRAM_TOOLCHAIN:-}"
ROOT_LABEL="OCTAGRAM_ROOT"
# GPT partition names may be up to 36 characters, but a FAT volume label is
# limited to 11 (mkfs.vfat rejects anything longer), so the two are kept apart.
EFI_LABEL="OCTAGRAM_EFI"
EFI_FS_LABEL="OCTAGRAMEFI"
WORK="$(mktemp -d)"
cleanup() { mountpoint -q "$WORK/efi" && umount "$WORK/efi" || true; mountpoint -q "$WORK/root" && umount "$WORK/root" || true; rm -rf "$WORK"; }
trap cleanup EXIT

die() { echo "ERROR: $*" >&2; exit 1; }

while (($#)); do
  case "$1" in
    --toolchain) TOOLCHAIN="${2:-}"; shift 2 ;;
    --kernel) KERNEL="${2:-}"; shift 2 ;;
    -h|--help) sed -n '2,7p' "$0"; exit 0 ;;
    -*) die "Unknown option: $1" ;;
    *)
      if [[ -z "$DISK" ]]; then DISK="$1"; else KERNEL="$1"; fi
      shift
      ;;
  esac
done

[[ $EUID -eq 0 ]] || die "Run with sudo."
[[ -n "$DISK" ]] || die "Usage: sudo $0 [--toolchain DIR] /dev/sdX [kernel-file]"
[[ -b "$DISK" ]] || die "$DISK is not a block device."
[[ -f "$KERNEL" ]] || die "Kernel not found: $KERNEL"
DISK_TYPE="$(lsblk -dn -o TYPE "$DISK" | tr -d '[:space:]')"
[[ "$DISK_TYPE" == "disk" || "$DISK_TYPE" == "loop" ]] || die "Pass a whole disk or loop device, not a partition."
for cmd in lsblk sgdisk partprobe mkfs.vfat mkfs.ext2 mount umount blkid; do
  command -v "$cmd" >/dev/null || die "Missing required command: $cmd"
done
((${#EFI_FS_LABEL} <= 11)) || die "FAT label '$EFI_FS_LABEL' is longer than 11 characters."
((${#ROOT_LABEL} <= 16)) || die "ext2 label '$ROOT_LABEL' is longer than 16 characters."

echo "TARGET DISK:"
lsblk -o NAME,SIZE,MODEL,TRAN,RM,TYPE,MOUNTPOINTS "$DISK"
echo
# The kernel looks for a persistent root on internal SATA first and falls back
# to USB mass storage, so an installation on a flash drive only becomes '/' on
# a machine without a SATA installation. Nothing here depends on that order;
# the target may be either kind of disk.
DISK_TRANSPORT="$(lsblk -dn -o TRAN "$DISK" | tr -d '[:space:]')"
DISK_REMOVABLE="$(lsblk -dn -o RM "$DISK" | tr -d '[:space:]')"
if [[ "$DISK_TRANSPORT" == "usb" || "$DISK_REMOVABLE" == "1" ]]; then
  echo "USB flash drive detected ($DISK_TRANSPORT, removable=$DISK_REMOVABLE)."
  echo "At boot the kernel prefers a SATA root; this USB root is used when no"
  echo "SATA installation is present. Firmware must be able to boot this drive in UEFI mode."
  echo
fi
echo "WARNING: ALL DATA ON $DISK WILL BE DESTROYED."
read -r -p "Type exactly ERASE-$DISK to continue: " answer
[[ "$answer" == "ERASE-$DISK" ]] || die "Confirmation did not match."

# Unmount any mounted child partitions before replacing the partition table.
while read -r node; do
  [[ -n "$node" ]] || continue
  if findmnt -rn -S "$node" >/dev/null; then umount "$node"; fi
done < <(lsblk -lnpo NAME "$DISK" | tail -n +2)

sgdisk --zap-all "$DISK"
sgdisk --clear \
  --new=1:2048:+512M --typecode=1:EF00 --change-name=1:"$EFI_LABEL" \
  --new=2:0:0 --typecode=2:8300 --change-name=2:"$ROOT_LABEL" "$DISK"
partprobe "$DISK"
udevadm settle || true

if [[ "$DISK" =~ [0-9]$ ]]; then
  EFI_PART="${DISK}p1"; ROOT_PART="${DISK}p2"
else
  EFI_PART="${DISK}1"; ROOT_PART="${DISK}2"
fi
for _ in {1..30}; do [[ -b "$EFI_PART" && -b "$ROOT_PART" ]] && break; sleep 1; done
[[ -b "$EFI_PART" && -b "$ROOT_PART" ]] || die "Partition nodes did not appear."

mkfs.vfat -F 32 -n "$EFI_FS_LABEL" "$EFI_PART"
mkfs.ext2 -F -L "$ROOT_LABEL" "$ROOT_PART"
mkdir -p "$WORK/efi" "$WORK/root"
mount "$EFI_PART" "$WORK/efi"
mount "$ROOT_PART" "$WORK/root"

mkdir -p "$WORK/efi/EFI/BOOT" "$WORK/efi/boot/limine" \
  "$WORK/root"/{dev,bin,lib,lib/tcc,toolchain/bin,share/octagram,include,include/sys,tmp,home/octagram,etc,var/log,var/lib/octagram/packages,opt,apps,usr/bin,usr/local/bin,mnt}
cp "$KERNEL" "$WORK/efi/boot/kernel"
cp limine.conf "$WORK/efi/boot/limine/limine.conf"

# Limine's removable-media UEFI loader makes the disk independently bootable.
[[ -f limine/BOOTX64.EFI ]] || die "Build Limine first (make limine/limine)."
cp limine/BOOTX64.EFI "$WORK/efi/EFI/BOOT/BOOTX64.EFI"
[[ -f limine/BOOTIA32.EFI ]] && cp limine/BOOTIA32.EFI "$WORK/efi/EFI/BOOT/BOOTIA32.EFI" || true
[[ -f limine/limine-bios.sys ]] && cp limine/limine-bios.sys "$WORK/efi/boot/limine/" || true

# Optional native toolchain. /toolchain/bin is on the OCTAGRAM shell PATH, so
# the guest can run `rustc --version` and `cargo build --offline` right after
# boot without any further configuration.
if [[ -n "$TOOLCHAIN" ]]; then
  [[ -d "$TOOLCHAIN/bin" ]] || die "--toolchain needs a directory containing bin/"
  cp -R "$TOOLCHAIN/bin" "$WORK/root/toolchain/"
  [[ -d "$TOOLCHAIN/lib" ]] && cp -R "$TOOLCHAIN/lib" "$WORK/root/toolchain/"
  chmod -R u+rwX,go+rX "$WORK/root/toolchain"
  if [[ -f "$TOOLCHAIN/toolchain.json" ]]; then
    cp "$TOOLCHAIN/toolchain.json" "$WORK/root/toolchain/toolchain.json"
  else
    echo "WARNING: $TOOLCHAIN has no toolchain.json; stage it with" \
      "tools/stage_octagram_toolchain.sh to record what was installed" >&2
  fi
  for binary in rustc cargo; do
    if [[ -f "$WORK/root/toolchain/bin/$binary" ]]; then
      chmod 0755 "$WORK/root/toolchain/bin/$binary"
    fi
  done
fi

printf '%s\n' 'OCTAGRAM-OS persistent root v1' > "$WORK/root/etc/octagram-root"
printf '%s\n' 'OCTAGRAM_OS_NAME="OCTAGRAM-OS"' 'OCTAGRAM_OS_ID=octagram' 'OCTAGRAM_OS_VERSION=1.0' > "$WORK/root/etc/os-release"
printf '%s\n' 'octagram:x:0:0:OCTAGRAM User:/home/octagram:/bin/sh' > "$WORK/root/etc/passwd"
printf '%s\n' 'export PATH=/bin:/usr/bin:/usr/local/bin:/toolchain/bin' > "$WORK/root/home/octagram/.profile"
cat > "$WORK/root/home/octagram/RUST.md" <<'RUST_MD'
OCTAGRAM Rust toolchain
========================

/toolchain/bin/rustc and /toolchain/bin/cargo are on PATH when the image was
built with tools/build_octagram_toolchain.sh and installed with
tools/install-disk.sh --toolchain DIR.

  rustc --version
  cargo new hello && cd hello && cargo run

/toolchain/toolchain.json records the Rust commit, LLVM version, and
libraries that were installed.

x86_64-unknown-octagram builds hosted programs; freestanding code uses
--target x86_64-unknown-none.

If rustc reports a missing linker, point OCTAGRAM_RUST_LINKER at a linker on
PATH (for example /toolchain/bin/ld), or install one at /toolchain/bin/ld.
RUST_MD
printf '%s\n' '# OCTAGRAM native application registry' > "$WORK/root/apps/apps.txt"
: > "$WORK/root/var/lib/octagram/packages/registry.txt"
sync
umount "$WORK/root"
umount "$WORK/efi"

echo
echo "OCTAGRAM-OS installed."
echo "EFI system partition: $EFI_PART"
echo "EXT2 persistent root: $ROOT_PART"
if [[ -n "$TOOLCHAIN" ]]; then
  echo "Native toolchain: installed into /toolchain (rustc, cargo)"
fi
echo "Select the disk's UEFI entry in firmware boot menu."
echo "Note: the kernel mounts a persistent root from SATA/AHCI first and falls"
echo "back to a USB mass-storage root; NVMe is not supported yet."
