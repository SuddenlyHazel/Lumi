# Invoked by the VM owner, inside the bare Alpine guest.
set -eu
D=/opt/debian
# A host service with UMask=0077 creates the unpack directory as 0700.
# The guest's unprivileged user must traverse its own chroot after setpriv.
chmod 0755 "$D"
mkdir -p "$D"/proc "$D"/dev "$D"/sys "$D"/run "$D"/data "$D"/tmp
mountpoint -q "$D/proc" || mount --bind /proc "$D/proc"
mountpoint -q "$D/sys" || mount --bind /sys "$D/sys"
mountpoint -q "$D/dev" || mount --bind /dev "$D/dev"
mkdir -p "$D"/dev/shm "$D"/dev/pts
mountpoint -q "$D/dev/pts" || mount --bind /dev/pts "$D/dev/pts"
mountpoint -q "$D/dev/shm" || mount -t tmpfs -o mode=1777,size=256m tmpfs "$D/dev/shm"
chmod 1777 "$D"/tmp
mkdir -p "$D"/opt/lumi
chmod 0755 "$D"/opt/lumi
cp /etc/resolv.conf "$D"/etc/resolv.conf
# The guest bridge refreshes only the chroot's hosts file when imports change.
# Keep the control socket so a resumed bridge can retire its predecessor.
cp /etc/hosts "$D"/opt/lumi/hosts-base
chmod 0644 "$D"/opt/lumi/hosts-base
mkdir -p -m 0700 "$D"/run/lumi
chown 1000:1000 "$D"/run/lumi
ln -sfn /run/lumi/hosts "$D"/etc/hosts
hostname > "$D"/etc/hostname
# SmolVM points HTTPS clients at its public CA bundle. Make the same path
# available inside Debian without exposing the VM agent's other /run files.
bundle=/run/smolvm/ca-bundle.pem
if test "${SSL_CERT_FILE:-}" = "$bundle"; then
    mkdir -p "$D"/run/smolvm
    cp "$bundle" "$D$bundle"
    chmod 0644 "$D$bundle"
elif test -f "$D$bundle"; then
    rm "$D$bundle"
fi
# Only the project and home directories and isolated venv need write access.
if ! test -e "$D"/var/lib/lumi-ready; then
    chown 1000:1000 "$D"/workspace "$D"/data "$D"/home/node
    chown -R 1000:1000 "$D"/opt/lumi/venv
    touch "$D"/var/lib/lumi-ready
fi
