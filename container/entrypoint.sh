#!/bin/sh
set -eu

umask 077
mkdir -p -m 0700 -- "$TMPDIR"
chmod 0700 -- "$TMPDIR"
exec /usr/local/bin/immich-partner-sync "$@"
