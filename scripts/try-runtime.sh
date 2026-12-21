#!/bin/sh
# Runs the patched Discord with the Cat-Cord runtime and the UI probe on,
# so the runtime log shows which gateway records and UI slots were hooked.
# Use it, send a message, then share ~/.local/share/catcord/runtime.log.
#
#   scripts/try-runtime.sh [extra Discord args]
set -eu

BIN=${CATCORD_PHOENIX_BIN:-$HOME/.local/share/catcord-phoenix/bin/discord-phoenix.catcord-real}
if [ ! -x "$BIN" ]; then
  echo "Patched Discord not found at $BIN (set CATCORD_PHOENIX_BIN)." >&2
  exit 1
fi

RT=${CATCORD_RUNTIME_LIB:-}
if [ -z "$RT" ]; then
  for c in \
    "${XDG_DATA_HOME:-$HOME/.local/share}/catcord/tooling/libcatcord_runtime.so" \
    /usr/lib/catcord/libcatcord_runtime.so
  do
    [ -f "$c" ] && { RT=$c; break; }
  done
fi
if [ -z "$RT" ] || [ ! -f "$RT" ]; then
  echo "No libcatcord_runtime.so found (set CATCORD_RUNTIME_LIB)." >&2
  exit 1
fi

DATA_HOME=${XDG_DATA_HOME:-$HOME/.local/share}
DATA=$DATA_HOME/catcord
mkdir -p "$DATA"

# Keep any existing preload ahead of ours.
if [ -n "${LD_PRELOAD:-}" ]; then
  LD_PRELOAD="$RT:$LD_PRELOAD"
else
  LD_PRELOAD=$RT
fi
export LD_PRELOAD

CATCORD_RUNTIME_HOOK_GATEWAY=${CATCORD_RUNTIME_HOOK_GATEWAY:-1}
CATCORD_RUNTIME_PROBE=${CATCORD_RUNTIME_PROBE:-1}
export CATCORD_RUNTIME_HOOK_GATEWAY CATCORD_RUNTIME_PROBE

# Transforms/plugins selected in the installer, if any.
if [ -f "$DATA/runtime.env" ]; then
  set -a
  . "$DATA/runtime.env"
  set +a
fi

echo "runtime: $RT"
echo "log:     $DATA/runtime.log"
exec "$BIN" "$@"
