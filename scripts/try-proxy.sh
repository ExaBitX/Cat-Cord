#!/bin/sh
# Live test for the Cat-Cord proxy (fakeNitro emoji links).
#
# Starts catcord-proxy, builds a CA bundle (system roots + Cat-Cord's
# constrained CA) and launches the patched Discord through it.
# Nothing is installed or changed permanently: the proxy keeps running
# until you stop it (or log out).
#
#   scripts/try-proxy.sh [extra Discord args]
#
# Overrides: CATCORD_PROXY_BIN, CATCORD_PHOENIX_BIN, CATCORD_PROXY_PORT.
set -eu

PROXY=${CATCORD_PROXY_BIN:-}
if [ -z "$PROXY" ]; then
  for c in \
    "${XDG_DATA_HOME:-$HOME/.local/share}/catcord/tooling/catcord-proxy" \
    /usr/lib/catcord/catcord-proxy \
    /usr/bin/catcord-proxy
  do
    [ -x "$c" ] && { PROXY=$c; break; }
  done
fi
if [ -z "$PROXY" ]; then
  echo "No catcord-proxy binary found. Set CATCORD_PROXY_BIN to one." >&2
  exit 1
fi

BIN=${CATCORD_PHOENIX_BIN:-$HOME/.local/share/catcord-phoenix/bin/discord-phoenix.catcord-real}
if [ ! -x "$BIN" ]; then
  echo "Patched Discord not found at $BIN (set CATCORD_PHOENIX_BIN)." >&2
  exit 1
fi

if [ -e /proc ] && ls -l /proc/[0-9]*/exe 2>/dev/null | grep -q "$BIN"; then
  echo "Discord is already running. Close it first, then run this again." >&2
  exit 1
fi

D=${XDG_DATA_HOME:-$HOME/.local/share}/catcord/proxy
PORT=${CATCORD_PROXY_PORT:-18463}
mkdir -p "$D"

# One proxy at a time; a second one fails to bind and is ignored.
"$PROXY" --port "$PORT" --data-dir "$D" \
  --intercept discord.com --intercept canary.discord.com \
  --intercept ptb.discord.com --intercept discordapp.com \
  --intercept .discord.gg >"$D/proxy.log" 2>&1 &

n=0
while [ ! -f "$D/ca.pem" ] && [ "$n" -lt 50 ]; do
  sleep 0.1 2>/dev/null || sleep 1
  n=$((n + 1))
done
if [ ! -f "$D/ca.pem" ]; then
  echo "The proxy did not start; see $D/proxy.log" >&2
  exit 1
fi

BUNDLE=
for sys in /etc/ssl/certs/ca-certificates.crt /etc/pki/tls/certs/ca-bundle.crt /etc/ssl/cert.pem; do
  [ -f "$sys" ] && { cat "$sys" "$D/ca.pem" > "$D/ca-bundle.pem"; BUNDLE=$D/ca-bundle.pem; break; }
done
if [ -z "$BUNDLE" ]; then
  echo "No system CA bundle found; set SSL_CERT_FILE yourself to a file with the system roots plus $D/ca.pem" >&2
  exit 1
fi

echo "Proxy on http://127.0.0.1:$PORT, CA bundle $BUNDLE"
echo "Launching $BIN"
SSL_CERT_FILE=$BUNDLE exec "$BIN" --proxy-server="http://127.0.0.1:$PORT" "$@"
