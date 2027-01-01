# Embedded in the host executable. Run only inside the draft Debian guest.
# No profile, project file, package URL, apt option or shell input from Pi.
set -eu
cd /
umask 022
exec </dev/null >/var/log/lumi-packages.log 2>&1
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
apt_run() {
    tool=$1
    shift
    "$tool" -o Dir::Etc::sourcelist=/etc/apt/sources.list.d/debian.sources \
        -o Dir::Etc::sourceparts=- -o Acquire::Retries=1 \
        -o Acquire::http::Timeout=20 -o Acquire::https::Timeout=20 \
        "$@"
}
apt_run apt-get --error-on=any update || exit 20
# apt-get can interpret a missing name containing "." as a regex. Match
# the entire name against the signed indexes before allowing installation.
index=$(mktemp /var/lib/apt/lumi-packages.XXXXXXXX)
trap 'rm -f "$index"' EXIT
apt_run apt-cache pkgnames >"$index"
for package do
    grep -Fxq -- "$package" "$index" || exit 21
done
apt_run apt-get -y --no-install-recommends --no-remove --no-upgrade install -- "$@"
