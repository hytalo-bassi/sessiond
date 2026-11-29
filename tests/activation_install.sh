#!/bin/sh
# Verify that the shipped activation templates install with final absolute paths.
set -eu

sessiond_dir=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)

if [ -z "${BIN_SOURCE:-}" ]; then
    if [ -f "$sessiond_dir/target/debug/theos-sessiond" ]; then
        BIN_SOURCE="$sessiond_dir/target/debug"
    else
        BIN_SOURCE="$sessiond_dir/target/release"
    fi
fi

stage=$(mktemp -d "${TMPDIR:-/tmp}/theos-activation-install.XXXXXX")
trap 'rm -rf "$stage"' EXIT HUP INT TERM

BIN_SOURCE="$BIN_SOURCE" \
PREFIX=/usr \
BINDIR=/usr/bin \
SCHEMA_DIR=/usr/share/theos/schemas.d \
DESTDIR="$stage" \
DBUS_SERVICES_DIR=/usr/share/dbus-1/services \
SYSTEMD_USER_DIR=/usr/lib/systemd/user \
sh "$sessiond_dir/scripts/install.sh" > "$stage/install.log"

service="$stage/usr/share/dbus-1/services/org.theos.Session1.service"
unit="$stage/usr/lib/systemd/user/theos-sessiond.service"
schema="$stage/usr/share/theos/schemas.d/config.quickshell_topbar.json"

test -x "$stage/usr/bin/theos-sessiond"
test -x "$stage/usr/bin/theosctl"
test -f "$service"
test -f "$unit"
test -f "$schema"

grep -Fx 'Name=org.theos.Session1' "$service" > /dev/null
grep -Fx 'Exec=/usr/bin/theos-sessiond --system-schema-dir /usr/share/theos/schemas.d' "$service" > /dev/null
grep -Fx 'SystemdService=theos-sessiond.service' "$service" > /dev/null
grep -Fx 'Type=dbus' "$unit" > /dev/null
grep -Fx 'BusName=org.theos.Session1' "$unit" > /dev/null
grep -Fx 'ExecStart=/usr/bin/theos-sessiond --system-schema-dir /usr/share/theos/schemas.d' "$unit" > /dev/null
grep -Fx 'RestartPreventExitStatus=3' "$unit" > /dev/null

if grep -F "$stage" "$service" "$unit" > /dev/null; then
    echo "error: staging prefix leaked into generated service files" >&2
    exit 1
fi

printf 'ACTIVATION_INSTALL_OK\n'
