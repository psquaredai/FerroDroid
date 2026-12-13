#!/usr/bin/env bash
# Fixture tests for contrib/systemd.sh: bash contrib/systemd-test.sh
#
# Nothing outside a temporary directory is touched. sudo, systemctl and systemd-analyze are
# fakes that log their arguments; the fake sudo only runs read-only `test` and `find` on
# fixture paths. Every host path the installer uses lives below the fixture root.
set -euo pipefail
cd -- "$(dirname -- "$0")/.."
script=$PWD/contrib/systemd.sh
(( EUID != 0 )) || { echo "Run the fixture tests as an unprivileged user." >&2; exit 1; }
base=$(mktemp -d)
trap 'chmod -R u+rwx -- "$base" 2>/dev/null || true; rm -rf -- "$base"' EXIT
failures=0

check() {
    local name=$1; shift
    if "$@"; then
        printf 'ok    %s\n' "$name"
    else
        printf 'FAIL  %s\n%s\n' "$name" "$output" >&2
        failures=$((failures + 1))
    fi
}

# Creates a fresh fixture root with fake tools and sets root, log and state.
new_root() {
    root=$base/$1
    log=$root/calls.log
    state=$root/state
    mkdir -p "$root"/{bin,build,home,tmp,data,state,run/systemd/system,etc/systemd/system,sys/fs/cgroup/ferrodroid}
    printf 'populated 0\n' > "$root/sys/fs/cgroup/ferrodroid/cgroup.events"
    : > "$log"
    cat > "$root/bin/sudo" <<'EOF'
#!/usr/bin/env bash
printf 'sudo %s\n' "$*" >> "$FAKE_LOG"
for arg in "$@"; do
    [[ $arg != /* || $arg == "$FAKE_ROOT"/* ]] || { echo "fake sudo: path outside fixture: $arg" >&2; exit 99; }
done
case $1 in
    -v) [[ ! -e $FAKE_STATE/activate-on-auth ]] || : > "$FAKE_STATE/service-active"; exit 0 ;;
    test|find) exec "$@" ;;
    systemctl) [[ $2 != start ]] || : > "$FAKE_STATE/${3#ferrodroidd.}-active"; exit 0 ;;
    *) exit 0 ;;
esac
EOF
    cat > "$root/bin/systemctl" <<'EOF'
#!/usr/bin/env bash
printf 'systemctl %s\n' "$*" >> "$FAKE_LOG"
unit=${*: -1}
case $1 in
    is-active) [[ -e $FAKE_STATE/${unit#ferrodroidd.}-active ]] ;;
    show)
        if [[ $3 == ActiveState ]]; then
            [[ ! -e $FAKE_STATE/query-error ]] || exit 1
            if [[ -e $FAKE_STATE/${unit#ferrodroidd.}-active ]]; then echo active; else echo inactive; fi
        fi ;;
    is-enabled) echo enabled ;;
    *) exit 0 ;;
esac
EOF
    cat > "$root/bin/systemd-analyze" <<'EOF'
#!/usr/bin/env bash
printf 'systemd-analyze %s\n' "$*" >> "$FAKE_LOG"
for file in "$@"; do
    [[ ! -f $file ]] || cp -- "$file" "$FAKE_STATE/"
done
EOF
    printf '#!/usr/bin/env bash\necho "  --systemd-socket"\n' > "$root/build/ferrodroidd"
    chmod 0755 "$root"/bin/* "$root/build/ferrodroidd"
}

# Places an installation like the one `install` creates.
installed() {
    local uid=${1:-$EUID} unit
    for unit in ferrodroidd.socket ferrodroidd.service; do
        sed -e "s|@UID@|$uid|g" -e "s|@DATA_DIR@|$root/data|g" "contrib/$unit" > "$root/etc/systemd/system/$unit"
    done
    mkdir -p "$root/usr/local/libexec"
    : > "$root/usr/local/libexec/ferrodroidd"
}

guest_cgroup() {
    local events=$root/sys/fs/cgroup/ferrodroid/cgroup.events
    if [[ -n ${2:-} ]]; then printf 'populated %s\n' "$2" > "$events"; else rm -- "$events"; fi
    mkdir -p "$root/sys/fs/cgroup/ferrodroid/$1"
    [[ -z ${2:-} ]] || printf 'populated %s\nfrozen 0\n' "$2" > "$root/sys/fs/cgroup/ferrodroid/$1/cgroup.events"
}

run() {
    local path=${PATH_OVERRIDE:-$root/bin:/usr/bin:/bin}
    set +e
    output=$(env -i HOME="$root/home" PATH="$path" TMPDIR="$root/tmp" \
        FERRODROID_SYSTEMD_TEST_ROOT="$root" FERRODROID_DATA="$root/data" \
        FAKE_LOG="$log" FAKE_STATE="$state" FAKE_ROOT="$root" \
        bash "$script" "$1" 2>&1)
    status=$?
    set -e
}

succeeded() { (( status == 0 )); }
failed_with() { (( status != 0 )) && [[ $output == *"$1"* ]]; }
logged() { grep -q -- "$1" "$log"; }
not_logged() { ! grep -q -- "$1" "$log"; }
no_privileged_change() { ! grep -Eq '^sudo (install|rm|systemctl)' "$log"; }
safe_advice() {
    [[ $output != *kill* && $output != *--force* && $output != *"rm -"* && $output != *umount* ]]
}
english() { ! grep -Eq 'Bitte|Entfernt|Installiert|ä|ö|ü' <<< "$output"; }

new_root check
run check
check "check verifies units without sudo" eval 'succeeded && logged "^systemd-analyze verify" && not_logged "^sudo"'

new_root fresh
run install
check "fresh install uses sudo only for the fixture paths" eval \
    'succeeded && logged "^sudo install -D -o root -g root -m 0755 .* $root/usr/local/libexec/ferrodroidd$" && logged "^sudo systemctl enable ferrodroidd.socket" && english'
check "rendered units pin the desktop user and data directory" eval \
    'grep -qx "SocketUser=$EUID" "$state/ferrodroidd.socket" && grep -qF -- "--allow-user $EUID --data-dir \"$root/data\"" "$state/ferrodroidd.service"'

new_root exists
installed
run install
check "install refuses existing units" eval 'failed_with "already exists" && no_privileged_change'

new_root program
mkdir -p "$root/usr/local/libexec"
: > "$root/usr/local/libexec/ferrodroidd"
run install
check "install refuses an existing engine" eval 'failed_with "already exists" && no_privileged_change'

new_root endpoint
mkdir -p "$root/run/ferrodroid"
: > "$root/run/ferrodroid/daemon.sock"
run install
check "install refuses a non-socket endpoint" eval 'failed_with "Unexpected daemon socket" && no_privileged_change'

new_root remove
installed
run remove
check "remove of an idle installation" eval \
    'succeeded && logged "^sudo -v" && logged "^sudo systemctl disable ferrodroidd.socket" && logged "^sudo rm -- $root/etc/systemd/system/ferrodroidd.socket" && english'

new_root unmanaged
installed
sed -i '1d' "$root/etc/systemd/system/ferrodroidd.service"
run remove
check "remove refuses unmanaged units" eval 'failed_with "unmanaged unit" && no_privileged_change'

new_root other-user
installed $((EUID + 1))
run remove
check "remove refuses another user's socket" eval 'failed_with "different user" && no_privileged_change'

new_root active
installed
: > "$state/service-active"
run remove
check "remove refuses an active engine" eval 'failed_with "service is not stopped" && not_logged "^sudo" && safe_advice'

new_root listening
installed
: > "$state/socket-active"
run remove
check "remove refuses an active socket" eval 'failed_with "socket is not stopped" && not_logged "^sudo"'

new_root query-error
installed
: > "$state/query-error"
run remove
check "remove refuses an unknown unit state" eval 'failed_with "Cannot check" && not_logged "^sudo"'

new_root race
installed
: > "$state/activate-on-auth"
run remove
check "remove checks the engine again after authentication" eval 'failed_with "service is not stopped" && no_privileged_change'

new_root guest
installed
guest_cgroup game-1 1
run remove
check "remove refuses running guests" eval 'failed_with "guests may still be running" && no_privileged_change && safe_advice'

new_root unknown-guest
installed
guest_cgroup game-1
run remove
check "remove treats an unreadable guest cgroup as running" eval 'failed_with "guests may still be running" && no_privileged_change'

new_root records
installed
mkdir -p "$root/run/ferrodroid/lifecycle"
: > "$root/run/ferrodroid/lifecycle/game-1.json"
run remove
check "remove refuses leftover ownership records" eval \
    'failed_with "ownership records remain" && logged "^sudo find" && no_privileged_change && safe_advice && english'

new_root symlink
installed
mkdir -p "$root/run/ferrodroid"
ln -s "$root/state" "$root/run/ferrodroid/lifecycle"
run remove
check "remove refuses symlinked records" eval 'failed_with "ownership records remain" && no_privileged_change'

new_root clean
installed
mkdir -p "$root/run/ferrodroid/lifecycle"
guest_cgroup game-1 0
run remove
check "remove after clean recovery" eval 'succeeded && logged "^sudo rm --"'

new_root real-tools
installed
PATH_OVERRIDE=/usr/bin:/bin run remove
check "test mode never uses real privileged tools" eval 'failed_with "Test mode needs a fake" && [[ ! -s $log ]]'

if (( failures )); then
    echo "$failures fixture test(s) failed." >&2
    exit 1
fi
echo "All systemd fixture tests passed."
