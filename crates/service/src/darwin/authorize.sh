# Positional arguments, never interpolated into the shell or AppleScript source.
set -eu
umask 077
cd /
dir=$(/usr/bin/mktemp -d /private/var/run/zephyr-host.XXXXXXXX)
cleanup() {
    /bin/rm -f "$dir/host"
    /bin/rmdir "$dir"
}
trap cleanup EXIT
# Only the original user may open the resource. Hash the exact root-private
# copy before it gets execute permission. Limit the copy to 64 MiB.
/usr/bin/sudo -n -u "#$1" -- /bin/dd "if=$4" bs=65536 count=1024 > "$dir/host" 2>/dev/null
digest=$(/usr/bin/shasum -a 256 < "$dir/host")
test "${digest%% *}" = "$5"
/bin/chmod 700 "$dir/host"
(
    trap cleanup EXIT
    "$dir/host" run "$1" "$2" "$3"
) </dev/null >/dev/null 2>&1 &
trap - EXIT
