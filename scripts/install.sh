#!/bin/sh
# Install theos-sessiond binaries, D-Bus activation file, systemd user unit,
# and the shipped schemas used by theOS clients.
#
# Overrides:
#   PREFIX, BINDIR   Installation directories. BINDIR is expanded into service files.
#   BIN_SOURCE       Directory containing built binaries (default: ../target/release).
#   XDG_DATA_HOME    Base for per-user D-Bus and systemd service directories.
#   DBUS_SERVICES_DIR, SYSTEMD_USER_DIR, SCHEMA_DIR  Exact destination directories.
#   DESTDIR          Stage all files under this prefix; service files keep the
#                    final BINDIR and SCHEMA_DIR paths, not the staging paths.
set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
SOURCE_DIR=${SOURCE_DIR:-$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)}
PREFIX=${PREFIX:-$HOME/.local}
BINDIR=${BINDIR:-$PREFIX/bin}
DATA_HOME=${XDG_DATA_HOME:-$HOME/.local/share}
DBUS_SERVICES_DIR=${DBUS_SERVICES_DIR:-$DATA_HOME/dbus-1/services}
SYSTEMD_USER_DIR=${SYSTEMD_USER_DIR:-$DATA_HOME/systemd/user}
SCHEMA_DIR=${SCHEMA_DIR:-$DATA_HOME/theos/schemas.d}
BIN_SOURCE=${BIN_SOURCE:-$SOURCE_DIR/target/release}
DESTDIR=${DESTDIR:-}

SERVICE_NAME=org.theos.Session1
SYSTEMD_UNIT=theos-sessiond.service
SHIPPED_SCHEMAS="config.launcher.json config.quickshell_topbar.json config.ui.json"

case "$BINDIR" in
    /*) ;;
    *) BINDIR="$PWD/$BINDIR" ;;
esac
case "$SCHEMA_DIR" in
    /*) ;;
    *) SCHEMA_DIR="$PWD/$SCHEMA_DIR" ;;
esac

for binary in theos-sessiond theosctl; do
    if [ ! -f "$BIN_SOURCE/$binary" ]; then
        echo "error: missing built binary $BIN_SOURCE/$binary" >&2
        echo "hint: cargo build --release --manifest-path sessiond/Cargo.toml" >&2
        exit 1
    fi
done

for schema in $SHIPPED_SCHEMAS; do
    if [ ! -f "$SOURCE_DIR/schemas/$schema" ]; then
        echo "error: missing shipped schema $SOURCE_DIR/schemas/$schema" >&2
        exit 1
    fi
done

# Escape characters that are special in the sed replacement. Install paths are
# embedded verbatim; a staging prefix must not leak into the generated files.
escape_sed() {
    printf '%s' "$1" | sed -e 's/[\\&|]/\\&/g'
}
escaped_bindir=$(escape_sed "$BINDIR")
escaped_schemadir=$(escape_sed "$SCHEMA_DIR")

tmp=$(mktemp -d "${TMPDIR:-/tmp}/theos-sessiond-install.XXXXXX")
trap 'rm -rf "$tmp"' EXIT HUP INT TERM

sed -e "s|@BINDIR@|$escaped_bindir|g" \
    -e "s|@SCHEMA_DIR@|$escaped_schemadir|g" \
    "$SOURCE_DIR/dbus/$SERVICE_NAME.service.in" > "$tmp/$SERVICE_NAME.service"
sed -e "s|@BINDIR@|$escaped_bindir|g" \
    -e "s|@SCHEMA_DIR@|$escaped_schemadir|g" \
    "$SOURCE_DIR/systemd/$SYSTEMD_UNIT.in" > "$tmp/$SYSTEMD_UNIT"

install -Dm755 "$BIN_SOURCE/theos-sessiond" "$DESTDIR$BINDIR/theos-sessiond"
install -Dm755 "$BIN_SOURCE/theosctl" "$DESTDIR$BINDIR/theosctl"
for schema in $SHIPPED_SCHEMAS; do
    install -Dm644 "$SOURCE_DIR/schemas/$schema" "$DESTDIR$SCHEMA_DIR/$schema"
done
install -Dm644 "$tmp/$SERVICE_NAME.service" \
    "$DESTDIR$DBUS_SERVICES_DIR/$SERVICE_NAME.service"
install -Dm644 "$tmp/$SYSTEMD_UNIT" "$DESTDIR$SYSTEMD_USER_DIR/$SYSTEMD_UNIT"

printf 'ok: %s/theos-sessiond\n' "$BINDIR"
printf 'ok: %s/theosctl\n' "$BINDIR"
printf 'ok: %s/%s (Exec=%s/theos-sessiond --system-schema-dir %s)\n' \
    "$DBUS_SERVICES_DIR" "$SERVICE_NAME" "$BINDIR" "$SCHEMA_DIR"
printf 'ok: %s/%s (ExecStart=%s/theos-sessiond --system-schema-dir %s)\n' \
    "$SYSTEMD_USER_DIR" "$SYSTEMD_UNIT" "$BINDIR" "$SCHEMA_DIR"
for schema in $SHIPPED_SCHEMAS; do
    printf 'ok: %s/%s\n' "$SCHEMA_DIR" "$schema"
done

if [ -z "$DESTDIR" ]; then
    printf 'note: reload the session bus and run systemctl --user daemon-reload\n'
fi
