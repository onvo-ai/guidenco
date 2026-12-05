#!/usr/bin/env bash
# Turn a stock Raspberry Pi OS Lite (arm64) image into a guidenco image.
#
#   sudo image/build-image.sh <raspios-lite-arm64.img> <guidenco binary> <cloudflared .deb> <out.img>
#
# Nothing runs inside the image: files are copied in and config edited, so no
# emulation is needed and the result is the stock OS plus exactly this:
#   /usr/local/bin/guidenco, /usr/local/bin/cloudflared
#   /etc/guidenco/config.env, the systemd unit (enabled)
#   boot overlays for the HDMI-to-CSI bridge and the USB keyboard/mouse gadget
#   faster Bluetooth advertising, hostname "guidenco"
#   guidenco.txt on the boot partition, for settings editable from any computer
# The API token is NOT in the image: each device makes its own on first boot.
set -euo pipefail

[[ $# -eq 4 ]] || { echo "usage: $0 <base.img> <guidenco> <cloudflared.deb> <out.img>" >&2; exit 2; }
BASE=$1 BIN=$2 DEB=$3 OUT=$4
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(dirname "$HERE")
[[ $EUID -eq 0 ]] || { echo "run as root (needs loop devices and mounts)" >&2; exit 1; }
file -b "$BIN" | grep -q "ARM aarch64" || { echo "$BIN is not an aarch64 binary" >&2; exit 1; }

WORK=$(mktemp -d)
LOOPS=()
cleanup() {
  set +e
  mountpoint -q "$WORK/root" && umount "$WORK/root"
  for l in "${LOOPS[@]}"; do losetup -d "$l"; done
  rm -rf "$WORK"
}
trap cleanup EXIT

cp --sparse=always "$BASE" "$OUT"
# Room for ~45 MB of binaries. The OS grows the root partition to fill the
# card on first boot anyway; this only has to fit what we add.
truncate -s +192M "$OUT"
echo ", +" | sfdisk -q -N 2 "$OUT"

# The root partition goes on a loop device by offset, which works without udev
# making partition nodes. The FAT boot partition is edited with mtools, which
# needs neither a loop device nor vfat support in the kernel.
part() {  # part <n>: "start size" in bytes
  sfdisk -J "$OUT" | python3 -c "import json,sys; p=json.load(sys.stdin)['partitiontable']['partitions'][$1-1]; print(p['start']*512, p['size']*512)"
}
read -r ROOT_OFF ROOT_SIZE < <(part 2)
read -r BOOT_OFF _ < <(part 1)
P2=$(losetup -f --show -o "$ROOT_OFF" --sizelimit "$ROOT_SIZE" "$OUT")
LOOPS+=("$P2")
e2fsck -fy "$P2" >/dev/null || [[ $? -lt 4 ]]
resize2fs "$P2" >/dev/null 2>&1

R=$WORK/root
mkdir -p "$R"
mount "$P2" "$R"
export MTOOLS_SKIP_CHECK=1
BOOT=$WORK/boot   # local copies of the boot files we change, written back at the end
mkdir -p "$BOOT"
mcopy -n -i "$OUT@@$BOOT_OFF" ::config.txt "$BOOT/config.txt" \
  || { echo "no config.txt on the boot partition; is this Raspberry Pi OS?" >&2; exit 1; }

# Binaries.
install -m 0755 "$BIN" "$R/usr/local/bin/guidenco"
dpkg-deb -x "$DEB" "$WORK/cf"
install -m 0755 "$WORK/cf/usr/bin/cloudflared" "$R/usr/local/bin/cloudflared"

# Configuration. No API_TOKEN line: its absence is what makes first boot
# generate one for this device.
install -d -m 0755 "$R/etc/guidenco"
install -m 0600 "$HERE/config.env" "$R/etc/guidenco/config.env"
install -m 0644 "$HERE/guidenco.txt" "$BOOT/guidenco.txt"

# Service, enabled the way systemctl enable would.
install -m 0644 "$REPO/guidenco.service" "$R/etc/systemd/system/guidenco.service"
ln -sf /etc/systemd/system/guidenco.service "$R/etc/systemd/system/multi-user.target.wants/guidenco.service"

# Boot overlays. camera_auto_detect claims the CSI port for Pi cameras, so it
# has to be off for the HDMI bridge's overlay to own it. dwc2 in peripheral
# mode makes the USB port a keyboard and mouse to the machine it plugs into.
# Both go under [all], since stock configs filter dwc2 to [cm4]/[cm5].
CFG=$BOOT/config.txt
sed -i 's/^\s*camera_auto_detect=1/camera_auto_detect=0/' "$CFG"
grep -q '^camera_auto_detect=0' "$CFG" || printf '\ncamera_auto_detect=0\n' >> "$CFG"
printf '\n# guidenco: HDMI-to-CSI bridge and USB keyboard/mouse gadget\n[all]\ndtoverlay=tc358743\ndtoverlay=dwc2,dr_mode=peripheral\n' >> "$CFG"
printf 'dwc2\nlibcomposite\ntc358743\n' > "$R/etc/modules-load.d/guidenco.conf"

# BlueZ advertises every 1.28 s by default, which makes the device slow to
# appear in a browser's pairing list. 160/240 x 0.625 ms = 100-150 ms.
BT=$R/etc/bluetooth/main.conf
if [[ -f $BT ]]; then
  if grep -qE '^\s*#?\s*MinAdvertisementInterval=' "$BT"; then
    sed -i 's/^\s*#\?\s*MinAdvertisementInterval=.*/MinAdvertisementInterval=160/; s/^\s*#\?\s*MaxAdvertisementInterval=.*/MaxAdvertisementInterval=240/' "$BT"
  elif grep -q '^\[LE\]' "$BT"; then
    sed -i '/^\[LE\]/a MinAdvertisementInterval=160\nMaxAdvertisementInterval=240' "$BT"
  else
    printf '\n[LE]\nMinAdvertisementInterval=160\nMaxAdvertisementInterval=240\n' >> "$BT"
  fi
fi

# A name to find it by (guidenco.local). Raspberry Pi Imager's own settings
# replace this if you set a hostname there.
echo guidenco > "$R/etc/hostname"
sed -i 's/^127\.0\.1\.1\s.*/127.0.1.1\tguidenco/' "$R/etc/hosts"

for f in config.txt guidenco.txt; do
  mcopy -o -i "$OUT@@$BOOT_OFF" "$BOOT/$f" "::$f"
done

sync
echo "built $OUT"
