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
(( EUID != 0 )) || die "Run this script as the desktop user, without sudo."
[[ -d /run/systemd/system ]] || die "systemd is not running."
unit_dir=/etc/systemd/system
program=/usr/local/libexec/ferrodroidd
service=ferrodroidd.service
socket=ferrodroidd.socket
endpoint=/run/ferrodroid/daemon.sock
marker='# Managed by FerroDroid (contrib/systemd.sh)'
data=${FERRODROID_DATA:-${XDG_DATA_HOME:-"$HOME/.local/share"}/ferrodroid}
[[ ${FERRODROID_RUNTIME:-/run/ferrodroid} == /run/ferrodroid ]] || die "Use the default runtime directory for the system service."
[[ $data = /* && $data != / && $data != *[[:cntrl:]]* && $data != *'%'* && $data != *'"'* && $data != *'\'* ]] ||
    die "Use an absolute data directory without control characters, quotes, backslashes or percent signs."

if [[ $mode == remove ]]; then
    for unit in "$socket" "$service"; do
        [[ -f $unit_dir/$unit && ! -L $unit_dir/$unit ]] && grep -Fxq "$marker" "$unit_dir/$unit" ||
            die "Refusing to remove an unmanaged unit: $unit"
    done
    grep -Fxq "SocketUser=$EUID" "$unit_dir/$socket" || die "The socket belongs to a different user."
    systemctl is-active --quiet "$service" && die "The engine is active. Stop all guests and the service first."
    echo "Entfernt den FerroDroid-Dienst und die installierte Engine. Android-Daten bleiben erhalten."
    echo "Bitte gib dein sudo-Passwort direkt hier in Alacritty ein."
    sudo systemctl disable --now "$socket"
    sudo rm -- "$unit_dir/$socket" "$unit_dir/$service" "$program"
    sudo systemctl daemon-reload
    exit 0
fi

binary="$PWD/target/release/ferrodroidd"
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
sed "s|^ExecStart=:$program |ExecStart=:$temp/ferrodroidd |" "$temp/$service" > "$temp/check/$service"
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
    echo "Der bisherige Daemon bleibt aktiv. Die Umstellung erfolgt beim nächsten Systemstart."
fi
echo "Installiert die Engine und zwei systemd-Units als root. Nur dein Konto und root erhalten Zugriff."
echo "Aktiviert den privaten Socket für den automatischen Start bei Bedarf. Keine Änderung an sudoers."
echo "Bitte gib dein sudo-Passwort direkt hier in Alacritty ein. Abbrechen mit Strg+C."
sudo install -D -o root -g root -m 0755 "$temp/ferrodroidd" "$program"
sudo install -o root -g root -m 0644 "$temp/$service" "$temp/$socket" "$unit_dir/"
sudo systemctl daemon-reload
sudo systemctl enable "$socket"
if [[ ! -e $endpoint && ! -L $endpoint ]]; then
    sudo systemctl start "$socket"
    systemctl is-active --quiet "$socket"
fi
systemctl is-enabled "$socket"
echo "FerroDroid wurde eingerichtet."
