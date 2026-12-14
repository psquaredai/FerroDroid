# Executed by the Android shell. Arguments are package, activity, mode and installer path or revision.
installed=
n=0
while [ "$n" -lt 90 ]; do
    if [ "$(getprop sys.boot_completed)" = 1 ]; then
        if [ "$3" = store ]; then
            exec am start -a android.intent.action.VIEW -d "market://details?id=$1" -p com.android.vending
        fi
        if [ "$3" = install ] && [ -z "$installed" ]; then
            pm install -R --pkg "$1" "$4"/*.apk || exit 125
            installed=yes
        fi
        if [ "$3" = library ] && [ -z "$installed" ]; then
            marker=/data/ferrodroid-installed
            if [ "$(cat "$marker" 2>/dev/null)" != "$4" ] ||
               ! pm path --user 0 "$1" | grep -q '^package:'; then
                pm install -r --user 0 --pkg "$1" /data/ferrodroid-apks/*.apk || exit 125
                printf '%s' "$4" > "$marker" || exit 125
            fi
            installed=yes
        fi
        if [ "$2" != auto ]; then
            activity=$(cmd package resolve-activity --brief -n "$1/$2" 2>/dev/null | tail -n 1)
            case "$activity" in "$1"/?*) exec am start -n "$activity" ;; esac
        fi
        activity=$(cmd package resolve-activity --brief -a android.intent.action.MAIN \
            -c android.intent.category.LAUNCHER "$1" 2>/dev/null | tail -n 1)
        case "$activity" in "$1"/?*) exec am start -n "$activity" ;; esac
    fi
    n=$((n + 1))
    sleep 1
done
exit 124
