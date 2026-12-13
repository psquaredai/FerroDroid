#!/usr/bin/env bash
# Run as the desktop user. Only file installation and systemd management need sudo.
set -euo pipefail
umask 077
cd -- "$(dirname -- "$0")/.."
mode=${1:-check}
case "$mode" in
    install|check|remove) ;;
    *) echo "Usage: bash contrib/systemd.sh [check|install|remove]" >&2; exit 2 ;;
esac
die() { printf '%s\n' "$*" >&2; exit 1; }

# Disposable fixture mode for contrib/systemd-test.sh: every host path moves below the
# test root, and sudo, systemctl and systemd-analyze must be fakes from its bin directory.
test_root=${FERRODROID_SYSTEMD_TEST_ROOT:-}
if [[ -n $test_root ]]; then
    [[ $test_root = /* && -d $test_root ]] || die "FERRODROID_SYSTEMD_TEST_ROOT must be an existing absolute directory."
    for tool in sudo systemctl systemd-analyze; do
        [[ $(command -v "$tool") == "$test_root/bin/$tool" ]] || die "Test mode needs a fake $tool in $test_root/bin."
    done
fi

(( EUID != 0 )) || die "Run this script as the desktop user, without sudo."
[[ -d $test_root/run/systemd/system ]] || die "systemd is not running."
unit_dir=$test_root/etc/systemd/system
# The units always name the real paths; only the files written here move in test mode.
unit_program=/usr/local/libexec/ferrodroidd
program=$test_root$unit_program
service=ferrodroidd.service
socket=ferrodroidd.socket
endpoint=$test_root/run/ferrodroid/daemon.sock
records=$test_root/run/ferrodroid/lifecycle
guest_cgroups=$test_root/sys/fs/cgroup/ferrodroid
marker='# Managed by FerroDroid (contrib/systemd.sh)'
data=${FERRODROID_DATA:-${XDG_DATA_HOME:-"$HOME/.local/share"}/ferrodroid}
[[ ${FERRODROID_RUNTIME:-/run/ferrodroid} == /run/ferrodroid ]] || die "Use the default runtime directory for the system service."
[[ $data = /* && $data != / && $data != *[[:cntrl:]]* && $data != *'%'* && $data != *'"'* && $data != *'\'* ]] ||
    die "Use an absolute data directory without control characters, quotes, backslashes or percent signs."

# Succeeds when a guest cgroup may still hold processes. Unreadable state counts as running.
guests_running() {
    [[ -d ${guest_cgroups%/*} && -x ${guest_cgroups%/*} && ! -L $guest_cgroups ]] || return 0
    [[ -e $guest_cgroups ]] || return 1
    # cgroup v2 reports the entire subtree, including Android-created child groups.
    grep -qsx 'populated 0' "$guest_cgroups/cgroup.events" || return 0
    return 1
}

# Root owns this private directory. Only a successful, empty listing proves it is empty.
records_remain() {
    local first runtime=${records%/*}
    [[ -x ${runtime%/*} && ! -L $runtime && ! -L $records ]] || return 0
    [[ -e $runtime ]] || return 1
    [[ -d $runtime && -x $runtime ]] || return 0
    [[ -e $records ]] || return 1
    [[ -d $records ]] || return 0
    first=$(sudo find "$records" -mindepth 1 -maxdepth 1 -print -quit) || return 0
    [[ -n $first ]]
}

require_stopped() {
    local unit state
    for unit in "$socket" "$service"; do
        state=$(systemctl show -p ActiveState --value "$unit") || die "Cannot check $unit."
        case $state in
            inactive|failed) ;;
            *) die "$unit is not stopped. Stop all guests, the socket and the service first." ;;
        esac
    done
}

guest_advice="Save your progress, stop all guests normally and run the removal again. If guests of an earlier engine run remain, reboot first. Android data is kept."

if [[ $mode == remove ]]; then
    for unit in "$socket" "$service"; do
        [[ -f $unit_dir/$unit && ! -L $unit_dir/$unit ]] && grep -Fxq "$marker" "$unit_dir/$unit" ||
            die "Refusing to remove an unmanaged unit: $unit"
    done
    grep -Fxq "SocketUser=$EUID" "$unit_dir/$socket" || die "The socket belongs to a different user."
    require_stopped
    guests_running && die "Android guests may still be running. $guest_advice"
    echo "Removes the FerroDroid service and the installed engine. Android data is kept."
    echo "Enter your sudo password directly in this terminal."
    sudo -v
    # Check again after authentication: a client may have started the engine meanwhile.
    require_stopped
    guests_running && die "Android guests may still be running. $guest_advice"
    records_remain && die "Guests of an earlier engine run may still be running (their ownership records remain). $guest_advice"
    # Never stop an engine that started during the checks.
    sudo systemctl disable "$socket"
    require_stopped
    sudo rm -- "$unit_dir/$socket" "$unit_dir/$service" "$program"
    sudo systemctl daemon-reload
    exit 0
fi

if [[ -n $test_root ]]; then
    binary=$test_root/build/ferrodroidd
else
    binary=$PWD/target/release/ferrodroidd
fi
[[ -x $binary ]] || die "Build with cargo build --release --workspace --locked first."
"$binary" --help | grep -q -- '--systemd-socket' || die "Rebuild the daemon with socket activation support."
temp=$(mktemp -d)
trap 'rm -r -- "$temp"' EXIT
# Render the unit templates as the unprivileged user. The colon before the
# executable disables systemd environment substitution in the data path.
render() {
    local line
    while IFS= read -r line; do
        line=${line//@UID@/$EUID}
        printf '%s\n' "${line//@DATA_DIR@/"$data"}"
    done < "$1"
}
render "contrib/$socket" > "$temp/$socket"
render "contrib/$service" > "$temp/$service"
mkdir "$temp/check"
cp "$temp/$socket" "$temp/check/"
# Verify the units against a staged executable even before the first installation.
install -m 0755 "$binary" "$temp/ferrodroidd"
sed "s|^ExecStart=:$unit_program |ExecStart=:$temp/ferrodroidd |" "$temp/$service" > "$temp/check/$service"
systemd-analyze verify --man=no "$temp/check/$socket" "$temp/check/$service"
printf 'FerroDroid  ·  UID %s  ·  %s\n' "$EUID" "$data"
[[ $mode == check ]] && exit 0

for unit in "$socket" "$service"; do
    existing=$(systemctl show -p FragmentPath --value "$unit" 2>/dev/null || true)
    if [[ -n $existing || -e $unit_dir/$unit || -L $unit_dir/$unit ]]; then
        die "Unit $unit already exists. Remove the old installation before installing again."
    fi
done
[[ ! -e $program && ! -L $program ]] || die "$program already exists."
mkdir -p -- "$data"/{images,overlays,templates,instances}
[[ -O $data ]] || die "The data directory must belong to your desktop user."
if [[ -e $endpoint || -L $endpoint ]]; then
    [[ -S $endpoint && ! -L $endpoint && -O $endpoint ]] || die "Unexpected daemon socket owner or type."
    echo "The running engine stays active. The service takes over after the next reboot."
fi
echo "Installs the engine and two systemd units as root. Only your account and root get access."
echo "Enables the private socket so the engine starts on demand. sudoers stays unchanged."
echo "Enter your sudo password directly in this terminal. Press Ctrl+C to cancel."
sudo install -D -o root -g root -m 0755 "$temp/ferrodroidd" "$program"
sudo install -o root -g root -m 0644 "$temp/$service" "$temp/$socket" "$unit_dir/"
sudo systemctl daemon-reload
sudo systemctl enable "$socket"
if [[ ! -e $endpoint && ! -L $endpoint ]]; then
    sudo systemctl start "$socket"
    systemctl is-active --quiet "$socket"
fi
systemctl is-enabled "$socket"
echo "FerroDroid is set up."
