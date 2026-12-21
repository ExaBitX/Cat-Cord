//! Cat-Cord Patcher: downloads Discord's official Phoenix (Rust) build from
//! Discord's own update CDN, verifies it, and applies Cat-Cord's binary
//! patches locally. Discord's files are never redistributed by Cat-Cord;
//! everything is fetched from Discord at install time.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::error::Error;
use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

// Access-gate patch: overwrite the gate evaluator function's prologue
// `55 41 57` (push rbp; push r15) with `b0 01 c3` (mov al,1; ret),
// i.e. the check unconditionally returns "allowed". Evaluators are
// located structurally (code references to the phoenix-app-access
// experiment definitions, function boundaries from .eh_frame_hdr) —
// the same approach as Vendicated's patcher, simplified for ELF x86-64.
// Verified on development 2.0.101497 and canary 2.0.101583/101584.
// The byte pattern below (mapped from canary 2.0.101583) is kept as a
// fallback for builds where the structural search finds nothing.
const GATE_ORIGINAL: [u8; 67] = [
    0x60, 0xbc, 0x00, 0x00, 0xff, 0x74, 0x18, 0x80, 0xbf, 0x05, 0x8a, 0x00, 0x00, 0x00, 0x75, 0x0f,
    0x50, 0xe8, 0x0a, 0x00, 0x00, 0x00, 0x3c, 0x01, 0x0f, 0x94, 0xc0, 0x48, 0x83, 0xc4, 0x08, 0xc3,
    0x55, 0x41, 0x57, // <-- patch site
    0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x53, 0x48, 0x81, 0xec, 0xc8, 0x00, 0x00, 0x00, 0xb3, 0x02,
    0x83, 0xbf, 0x70, 0x34, 0x00, 0x00, 0x02, 0x0f, 0x84, 0x68, 0x01, 0x00, 0x00, 0x48, 0x83, 0xbf,
];
const GATE_SITE: usize = 32;
const GATE_PATCHED: [u8; 3] = [0xb0, 0x01, 0xc3];
const GATE_EXPERIMENTS: [&[u8]; 9] = [
    b"2026-11-phoenix-app-access",
    b"2026-12-phoenix-app-access",
    b"2026-12-phoenix-app-access-desktop",
    b"2027-01-phoenix-app-access",
    b"2027-01-phoenix-app-access-desktop",
    b"2027-02-phoenix-app-access",
    b"2027-02-phoenix-app-access-desktop",
    b"2027-03-phoenix-app-access",
    b"2027-03-phoenix-app-access-desktop",
];

// Experiments patch (mapped from development 2.0.101497 and canary
// 2.0.101583): the settings-panel visibility function tests a flag bit
// per panel through a jump table in .rodata placed right after the
// panel-title jump table. Panels 22 (DESKTOP_EXPERIMENTS), 23 (Build
// Overrides) and 24 (Developer Options) share one entry target, a
// `shr rsi, imm8` flag-test stub (bit 56 on dev/canary/ptb, bit 48
// on stable). Copying any return-true entry
// (`mov al,1; ret`) over the Experiments entry makes that panel
// visible; the other two stay restricted. Vendicated's older matcher
// (which expects `mov al,1` before the dispatch) no longer matches
// either build, so the table is located structurally instead: title
// strings -> references grouped by function (.eh_frame_hdr) -> title
// table -> nearby visibility dispatch. Any failed check just skips
// this patch (the gate patch still applies).
const RET_TRUE: [u8; 3] = [0xb0, 0x01, 0xc3];
// Restricted stub: `shr rsi, imm8` (48 c1 ee xx) — imm8 is the flag
// bit position, which differs per channel (56 on dev/canary/ptb,
// 48 on stable), so match the first 3 bytes + a sane shift amount.
fn is_restricted_stub(b: Option<&[u8]>) -> bool {
    matches!(b, Some([0x48, 0xC1, 0xEE, shift]) if *shift < 64)
}
const PANEL_TITLES: [&[u8]; 3] = [b"DESKTOP_EXPERIMENTS", b"Build Overrides", b"Developer Options"];

// Telemetry block (on by default; --allow-telemetry opts out):
// neutralize every automatic telemetry upload at its string literal
// in .rodata by overwriting it with NUL bytes (same length, so no
// offsets move). URL/DSN parsers reject NULs, so sending fails
// closed no matter what in-app settings or environment variables
// say — the env var *names* themselves are blanked so a set
// SENTRY_DSN cannot override the hardcoded DSN either. Targets,
// each required to appear exactly once in .rodata (mapped on
// development 2.0.101497 and canary 2.0.101583/101584):
//   - Sentry ingest host in the hardcoded DSN (crash reports funnel
//     through it; unparseable DSN logs "crash reports: the DSN
//     didn't parse" and disables the reporter)
//   - dc-telemetry.net (analytics upload host, single build site)
//   - datadog.discord.tools (APM trace upload host)
//   - "/science" route segment (analytics upload path on the
//     essential discord.com API host; the route file path
//     "routes/science.rs" is excluded by the following-byte check)
//   - SENTRY_DSN / HOOK_SENTRY_DSN / CRASH_REPORTS env names
// Staff bug-report uploads (vibeyard.tools, manual only) and all
// essential hosts (gateway, CDN, API) are left alone.

// Update check (on by default; --no-update-check opts out): Phoenix's
// built-in updater would silently replace this install with a stock
// build (wiping every patch), so its feed host is neutralized the
// same fail-closed way as telemetry. Updating is instead handled by
// Cat-Cord: patcher replaces bin/discord-phoenix with a small
// launcher wrapper (real binary kept as
// discord-phoenix.catcord-real) that, on every launch:
//   1. silently self-updates Cat-Cord's patcher/installer from the
//      latest GitHub release into ~/.local/share/catcord/tooling
//      (background, throttled to one check an hour, never notifies;
//      the installer prefers that copy over the system binaries)
//   2. compares the version in .catcord-install.json against
//      Discord's latest Phoenix manifest for the install's channel.
//      Up to date (or check failed): exec the real binary. Update
//      available: launch Discord now, silently apply the update in
//      the background after Discord exits, then show a cheerful
//      prompt to restart.
// CATCORD_SKIP_UPDATE_CHECK=1 bypasses both per launch.
const LAUNCHER_WRAPPER: &str = r##"#!/bin/sh
# Cat-Cord launcher wrapper for patched Discord (Phoenix).
# On every launch it:
#   1. silently self-updates Cat-Cord's patcher/installer from the
#      latest GitHub release into ~/.local/share/catcord/tooling
#      (background, at most once an hour, never notifies)
#   2. compares the installed version in .catcord-install.json
#      against Discord's latest Phoenix manifest for the install's
#      channel:
#      - up to date / check failed: exec the real binary (fail open,
#        so a network outage never locks the user out of Discord)
#      - update available: launch Discord now, silently update in the
#        background (after Discord exits, so files in use aren't
#        touched), then show a cheerful prompt to restart
# CATCORD_SKIP_UPDATE_CHECK=1 bypasses both.
SELF=$0
case $SELF in
  */*) ;;
  *) SELF=$(command -v -- "$SELF" 2>/dev/null || printf %s "$SELF") ;;
esac
if resolved=$(readlink -f -- "$SELF" 2>/dev/null); then SELF=$resolved; fi
BIN_DIR=$(dirname -- "$SELF")
INSTALL_DIR=$(dirname -- "$BIN_DIR")
REAL=$BIN_DIR/discord-phoenix.catcord-real

if [ ! -x "$REAL" ]; then
  printf 'catcord: real Discord binary not found at %s\n' "$REAL" >&2
  exit 1
fi

# --- 0. user hook plugins -------------------------------------------
# Installed with `catcord-patch --install-plugin <dir>`, each plugin is
# a folder with plugin.json and an executable hook.sh. Hooks get an
# event name as $1 plus CATCORD_* env vars, run bounded and are never
# allowed to break the launch.
PLUGIN_DIR=${XDG_DATA_HOME:-$HOME/.local/share}/catcord/plugins
run_hooks() {
  _event=$1
  [ -d "$PLUGIN_DIR" ] || return 0
  for _hook in "$PLUGIN_DIR"/*/hook.sh; do
    [ -x "$_hook" ] || continue
    grep -q '"enabled"[[:space:]]*:[[:space:]]*false' "${_hook%/*}/plugin.json" 2>/dev/null && continue
    if command -v timeout >/dev/null 2>&1; then
      CATCORD_EVENT=$_event CATCORD_INSTALL_DIR=$INSTALL_DIR CATCORD_REAL_BINARY=$REAL \
        timeout 5 "$_hook" "$_event" >/dev/null 2>&1 || true
    else
      CATCORD_EVENT=$_event CATCORD_INSTALL_DIR=$INSTALL_DIR CATCORD_REAL_BINARY=$REAL \
        "$_hook" "$_event" >/dev/null 2>&1 || true
    fi
  done
}
run_hooks pre-launch

# --- Cat-Cord proxy (opt-in until the message rewrite is complete) ---
# Started here so Discord can be pointed at it: HTTPS_PROXY is ignored
# by Phoenix, --proxy-server is honored, and SSL_CERT_FILE must hold
# the system roots plus our constrained CA (it replaces the store).
PROXY_ARG=""
plugin_proxy=false
RECEIPT_EARLY=$INSTALL_DIR/.catcord-install.json
if [ -f "$RECEIPT_EARLY" ]; then
  _px=$(sed -n 's/.*"proxy"[[:space:]]*:[[:space:]]*\([^,}]*\).*/\1/p' "$RECEIPT_EARLY" | head -n 1 | tr -d ' ')
  [ -n "$_px" ] && plugin_proxy=$_px
fi
if [ "${CATCORD_PROXY:-}" = "1" ] || [ "$plugin_proxy" = "true" ]; then
  TOOLING=${XDG_DATA_HOME:-$HOME/.local/share}/catcord/tooling
  PROXY_DIR=${XDG_DATA_HOME:-$HOME/.local/share}/catcord/proxy
  PROXY_PORT=${CATCORD_PROXY_PORT:-18463}
  PROXY_BIN=""
  for _c in "$TOOLING/catcord-proxy" /usr/lib/catcord/catcord-proxy /usr/bin/catcord-proxy; do
    [ -x "$_c" ] && { PROXY_BIN=$_c; break; }
  done
  if [ -n "$PROXY_BIN" ]; then
    mkdir -p "$PROXY_DIR" 2>/dev/null
    _pt=$(tr -d '\n' < "$RECEIPT_EARLY" 2>/dev/null | sed -n 's/.*"proxy_transforms"[[:space:]]*:[[:space:]]*\[\([^]]*\)\].*/\1/p' | tr ',' '\n' | sed 's/^[[:space:]]*//; s/^"//; s/"[[:space:]]*$//')
    [ -n "$_pt" ] && printf '%s\n' "$_pt" > "$PROXY_DIR/transforms.conf"
    # One proxy at a time: the lock is held by the running proxy.
    if command -v flock >/dev/null 2>&1; then
      ( flock -n 9 || exit 0
        exec "$PROXY_BIN" --port "$PROXY_PORT" --data-dir "$PROXY_DIR" \
          --intercept discord.com --intercept canary.discord.com \
          --intercept ptb.discord.com --intercept discordapp.com \
          --intercept .discord.gg
      ) 9>"$PROXY_DIR/.lock" >/dev/null 2>&1 &
    fi
    _n=0
    while [ ! -f "$PROXY_DIR/ca.pem" ] && [ "$_n" -lt 20 ]; do
      sleep 0.1 2>/dev/null || sleep 1
      _n=$((_n + 1))
    done
    for _sys in /etc/ssl/certs/ca-certificates.crt /etc/pki/tls/certs/ca-bundle.crt /etc/ssl/cert.pem; do
      [ -f "$_sys" ] || continue
      cat "$_sys" "$PROXY_DIR/ca.pem" > "$PROXY_DIR/ca-bundle.pem" 2>/dev/null && break
    done
    if [ -f "$PROXY_DIR/ca-bundle.pem" ]; then
      SSL_CERT_FILE=$PROXY_DIR/ca-bundle.pem
      export SSL_CERT_FILE
      PROXY_ARG="--proxy-server=http://127.0.0.1:$PROXY_PORT"
    fi
  fi
fi

# glibc defaults to 8 malloc arenas per core; in a 100+ thread process
# that fragments tens of MB of RSS away. Two arenas is plenty here and
# keeps the heap smaller. Respect an explicit user setting.
if [ -z "${MALLOC_ARENA_MAX:-}" ]; then
  MALLOC_ARENA_MAX=2
  export MALLOC_ARENA_MAX
fi

# Decoded-image cache: the binary's default is 64 MiB. Cap it lower
# on this memory-tight setup; it also shrinks the startup RSS spike.
# Respect an explicit user setting.
if [ -z "${GPUI_IMAGE_PAGE_BUDGET_MIB:-}" ]; then
  GPUI_IMAGE_PAGE_BUDGET_MIB=32
  export GPUI_IMAGE_PAGE_BUDGET_MIB
fi

# The startup burst grows the glibc heap to hundreds of MB and glibc
# then keeps it cached for the process lifetime. Trimming on free
# hands that memory back to the OS instead. Respect an explicit user
# setting.
if [ -z "${MALLOC_TRIM_THRESHOLD_:-}" ]; then
  MALLOC_TRIM_THRESHOLD_=0
  export MALLOC_TRIM_THRESHOLD_
fi

TOOLING=${XDG_DATA_HOME:-$HOME/.local/share}/catcord/tooling

# Load the Cat-Cord runtime (plugin host) when it is installed:
# shipped in the package under /usr/lib/catcord or refreshed into
# the tooling folder by the self-update below.
for _rt in "$TOOLING/libcatcord_runtime.so" /usr/lib/catcord/libcatcord_runtime.so; do
  [ -f "$_rt" ] || continue
  if [ -n "${LD_PRELOAD:-}" ]; then
    LD_PRELOAD="$_rt:$LD_PRELOAD"
  else
    LD_PRELOAD=$_rt
  fi
  export LD_PRELOAD
  break
done

# Runtime plugin switches written by the installer/patcher.
RT_ENV=${XDG_DATA_HOME:-$HOME/.local/share}/catcord/runtime.env
if [ -f "$RT_ENV" ]; then
  set -a
  . "$RT_ENV"
  set +a
fi

if [ "${CATCORD_SKIP_UPDATE_CHECK:-}" = "1" ]; then
  exec "$REAL" $PROXY_ARG "$@"
fi

version_lt() {
  _a=$1; _b=$2
  while [ -n "$_a" ] || [ -n "$_b" ]; do
    case $_a in *.*) _na=${_a%%.*}; _a=${_a#*.} ;; *) _na=$_a; _a= ;; esac
    case $_b in *.*) _nb=${_b%%.*}; _b=${_b#*.} ;; *) _nb=$_b; _b= ;; esac
    [ -z "$_na" ] && _na=0
    [ -z "$_nb" ] && _nb=0
    if [ "$_na" -lt "$_nb" ] 2>/dev/null; then return 0; fi
    if [ "$_na" -gt "$_nb" ] 2>/dev/null; then return 1; fi
  done
  return 1
}

# --- 1. silent Cat-Cord self-update ---------------------------------
# Refresh the patcher/installer used by Cat-Cord from the latest
# GitHub release, in the background and without any notification.
# Throttled to one check an hour via the stamp file's mtime, replaced
# atomically, failures ignored (the system copies keep working).
catcord_self_update() {
  command -v curl >/dev/null 2>&1 || return 0
  TOOLING=${XDG_DATA_HOME:-$HOME/.local/share}/catcord/tooling
  STAMP=$TOOLING/.version
  mkdir -p "$TOOLING" 2>/dev/null || return 0
  if [ -f "$STAMP" ] && [ -n "$(find "$STAMP" -mmin -60 2>/dev/null)" ]; then
    return 0
  fi
  if command -v flock >/dev/null 2>&1; then
    exec 9>"$TOOLING/.lock" || return 0
    flock -n 9 || return 0
  fi
  json=$(curl -fsSL --max-time 10 "https://api.github.com/repos/ExaBitX/Cat-Cord/releases/latest" 2>/dev/null) || json=""
  if [ -z "$json" ]; then
    touch "$STAMP" 2>/dev/null
    return 0
  fi
  tag=$(printf %s "$json" | grep -o '"tag_name": *"[^"]*"' | head -n 1 | sed 's/.*"\([^"]*\)"$/\1/')
  tag=${tag#v}
  case $tag in
    ''|*[!0-9.]*) touch "$STAMP" 2>/dev/null; return 0 ;;
  esac
  current=$(cat "$STAMP" 2>/dev/null)
  [ -n "$current" ] || current=0
  if version_lt "$current" "$tag"; then
    case $(uname -m 2>/dev/null) in
      aarch64|arm64) uarch=arm64; debarch=arm64 ;;
      *) uarch=x64; debarch=amd64 ;;
    esac
    ok=1
    # Releases ship real executables (.deb); pull the two binaries
    # out of it. Older releases had loose binaries, kept as fallback.
    deburl=$(printf %s "$json" | grep -o "https://[^\"]*_${debarch}\.deb\"" | head -n 1 | sed 's/"$//')
    if [ -n "$deburl" ]; then
      tmpdeb=$TOOLING/.catcord.deb
      exdir=$TOOLING/.extract
      rm -rf "$exdir"
      mkdir -p "$exdir"
      if curl -fsSL --max-time 180 -o "$tmpdeb" "$deburl" 2>/dev/null; then
        if command -v dpkg-deb >/dev/null 2>&1; then
          dpkg-deb -x "$tmpdeb" "$exdir" 2>/dev/null || true
        elif command -v ar >/dev/null 2>&1; then
          ( cd "$exdir" && ar x "$tmpdeb" 2>/dev/null && for f in data.tar.*; do [ -f "$f" ] && tar -xf "$f" 2>/dev/null; done )
        fi
      fi
      for name in catcord-patch catcord-installer; do
        src=$exdir/usr/bin/$name
        if [ -f "$src" ] && [ "$(od -An -tx1 -N4 "$src" 2>/dev/null | tr -d ' \n')" = "7f454c46" ]; then
          chmod 755 "$src" 2>/dev/null
          mv -f "$src" "$TOOLING/$name" || ok=0
        else
          ok=0
        fi
      done
      _rt=$exdir/usr/lib/catcord/libcatcord_runtime.so
      [ -f "$_rt" ] && cp -f "$_rt" "$TOOLING/libcatcord_runtime.so" 2>/dev/null
      _px=$exdir/usr/lib/catcord/catcord-proxy
      [ -f "$_px" ] && { cp -f "$_px" "$TOOLING/catcord-proxy" 2>/dev/null && chmod 755 "$TOOLING/catcord-proxy" 2>/dev/null; }
      rm -rf "$exdir" "$tmpdeb"
    else
      for name in catcord-patch catcord-installer; do
        url=$(printf %s "$json" | grep -o "https://[^\"]*${name}-linux-${uarch}\"" | head -n 1 | sed 's/"$//')
        [ -n "$url" ] || { ok=0; continue; }
        tmp=$TOOLING/$name.new
        if curl -fsSL --max-time 60 -o "$tmp" "$url" 2>/dev/null \
          && [ "$(od -An -tx1 -N4 "$tmp" 2>/dev/null | tr -d ' \n')" = "7f454c46" ]; then
          chmod 755 "$tmp" 2>/dev/null
          mv -f "$tmp" "$TOOLING/$name" || ok=0
        else
          rm -f "$tmp"
          ok=0
        fi
      done
    fi
    if [ "$ok" = 1 ]; then
      printf '%s\n' "$tag" > "$STAMP"
    else
      touch "$STAMP" 2>/dev/null   # retry in an hour, keep the old version
    fi
  else
    printf '%s\n' "$tag" > "$STAMP"
  fi
}

# Backgrounded: Discord startup is never delayed, and the user is
# never told (only the Discord update prompt below is visible).
if [ "${CATCORD_SKIP_SELF_UPDATE:-}" != "1" ] && [ "$plugin_self_update" != "false" ]; then
  catcord_self_update >/dev/null 2>&1 &
fi

RECEIPT=$INSTALL_DIR/.catcord-install.json
installed=""
channel="canary"
plugin_self_update="true"
plugin_background_updates="true"
if [ -f "$RECEIPT" ]; then
  installed=$(sed -n 's/.*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$RECEIPT" | head -n 1)
  ch=$(sed -n 's/.*"channel"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$RECEIPT" | head -n 1)
  [ -n "$ch" ] && channel=$ch
  su=$(sed -n 's/.*"catcord-self-update"[[:space:]]*:[[:space:]]*\([^,}]*\).*/\1/p' "$RECEIPT" | head -n 1 | tr -d ' ')
  bu=$(sed -n 's/.*"background-updates"[[:space:]]*:[[:space:]]*\([^,}]*\).*/\1/p' "$RECEIPT" | head -n 1 | tr -d ' ')
  [ -n "$su" ] && plugin_self_update=$su
  [ -n "$bu" ] && plugin_background_updates=$bu
  pref_plugins=$(tr -d '\n' < "$RECEIPT" 2>/dev/null | sed -n 's/.*"pref_plugins"[[:space:]]*:[[:space:]]*\[\([^]]*\)\].*/\1/p' | tr ',' ' ' | tr -d '"')

fi
case $installed in
  ''|*[!0-9.]*|.*.*.*.*) exec "$REAL" $PROXY_ARG "$@" ;;
esac

raw_arch=$(uname -m 2>/dev/null || printf x86_64)
case $raw_arch in
  x86_64|amd64) arch=x64 ;;
  aarch64|arm64) arch=arm64 ;;
  *) arch=$raw_arch ;;
esac
url="https://discord.com/api/updates/distributions/phoenix/manifests/latest?channel=$channel&platform=linux&arch=$arch"
latest=""
# Short deadline, no retry: this runs before Discord starts, and a
# slow network must never delay the launch (failure = fail open).
if command -v curl >/dev/null 2>&1; then
  json=$(curl -fsSL --max-time 3 "$url" 2>/dev/null) || json=""
  if [ -n "$json" ]; then
    latest=$(printf %s "$json" | tr -d ' \t\r\n' | grep -o '"host_version":\[[0-9,]*\]' | head -n 1 | sed 's/.*\[//; s/\].*//; s/,/./g')
  fi
fi
case $latest in
  ''|*[!0-9.]*) exec "$REAL" $PROXY_ARG "$@" ;;
esac

if [ "$plugin_background_updates" = "false" ]; then
  exec "$REAL" $PROXY_ARG "$@"
fi

if version_lt "$installed" "$latest"; then
  TOOLING=${XDG_DATA_HOME:-$HOME/.local/share}/catcord/tooling
  UPDATE_LOCK=$TOOLING/.update.lock
  UPDATE_STAMP=$TOOLING/.update-in-progress
  mkdir -p "$TOOLING" 2>/dev/null

  spawn_bg_update() {
    # Don't start a second updater if one is already running.
    if command -v flock >/dev/null 2>&1; then
      exec 9>"$UPDATE_LOCK" || exit 0
      flock -n 9 || exit 0
    else
      if [ -f "$UPDATE_STAMP" ] && [ -n "$(find "$UPDATE_STAMP" -mmin -120 2>/dev/null)" ]; then
        exit 0
      fi
      : > "$UPDATE_STAMP" 2>/dev/null || true
    fi

    # Whether the just-launched Discord (the real binary) is running.
    is_running() {
      for p in /proc/[0-9]*/exe; do
        t=$(readlink -f "$p" 2>/dev/null) || continue
        [ "$t" = "$REAL" ] && return 0
      done
      return 1
    }

    # Patcher used for the update (the self-updated tooling copy wins).
    patcher=""
    if [ -n "${CATCORD_PATCHER:-}" ] && [ -x "${CATCORD_PATCHER:-}" ]; then
      patcher=$CATCORD_PATCHER
    elif [ -x "$TOOLING/catcord-patch" ]; then
      patcher=$TOOLING/catcord-patch
    elif command -v catcord-patch >/dev/null 2>&1; then
      patcher=$(command -v catcord-patch)
    elif [ -x /usr/bin/catcord-patch ]; then
      patcher=/usr/bin/catcord-patch
    fi
    if [ -z "$patcher" ]; then
      rm -f "$UPDATE_STAMP" 2>/dev/null
      exit 0
    fi

    # Options from the install receipt (same ones the user chose).
    ex=$(sed -n 's/.*"experiments"[[:space:]]*:[[:space:]]*\([^,}]*\).*/\1/p' "$RECEIPT" | head -n 1 | tr -d ' ')
    tb=$(sed -n 's/.*"telemetry_blocked"[[:space:]]*:[[:space:]]*\([^,}]*\).*/\1/p' "$RECEIPT" | head -n 1 | tr -d ' ')
    cr=$(sed -n 's/.*"cef_removed"[[:space:]]*:[[:space:]]*\([^,}]*\).*/\1/p' "$RECEIPT" | head -n 1 | tr -d ' ')
    pp=$(sed -n 's/.*"perf_profile"[[:space:]]*:[[:space:]]*\([^,}]*\).*/\1/p' "$RECEIPT" | head -n 1 | tr -d ' ')
    ch=$(sed -n 's/.*"channel"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$RECEIPT" | head -n 1)
    [ -n "$ch" ] || ch="$channel"

    log=$TOOLING/update.log

    # 1. While Discord still runs, warm the cache: the big download
    #    happens now, so the final update after exit is quick.
    if "$patcher" --help 2>/dev/null | grep -q -- '--prefetch'; then
      "$patcher" --prefetch --channel "$ch" >>"$log" 2>&1 || true
    fi

    # 2. Wait for the old Discord to exit so files in use aren't
    #    overwritten, then make sure it wasn't relaunched meanwhile.
    sleep 3
    while is_running; do sleep 5; done
    is_running && exit 0

    # 3. Ask before patching. "Not now" keeps the old build and stops
    #    this updater; without a dialog, just announce it.
    msg="Discord is closed and $latest is ready (you have $installed).
Cat-Cord will update it in the background - keep using your PC, you'll be notified when it's done."
    if command -v zenity >/dev/null 2>&1; then
      zenity --question --title="Cat-Cord - update Discord?" --text="$msg" --ok-label="Update in background" --cancel-label="Not now" 2>/dev/null || exit 0
    elif command -v kdialog >/dev/null 2>&1; then
      kdialog --title "Cat-Cord - update Discord?" --yesno "$msg" --yes-label "Update in background" --no-label "Not now" 2>/dev/null || exit 0
    else
      command -v notify-send >/dev/null 2>&1 && notify-send "Cat-Cord" "Updating Discord to $latest in the background. You'll be notified when it's ready." 2>/dev/null
    fi

    # 4. Patch with the receipt's options.
    set -- --channel "$ch" --install-dir "$INSTALL_DIR"
    for _pid in ${pref_plugins:-}; do
      case $_pid in *[!a-zA-Z0-9_-]*) continue ;; esac
      set -- "$@" --enable-plugin "$_pid"
    done
    [ "$ex" = "false" ] && set -- "$@" --no-experiments
    [ "$tb" = "false" ] && set -- "$@" --allow-telemetry
    [ "$cr" = "true" ] && set -- "$@" --no-cef
    [ "$pp" = "true" ] && set -- "$@" --perf-profile

    if "$patcher" "$@" >>"$log" 2>&1; then
      rm -f "$UPDATE_STAMP" 2>/dev/null
      run_hooks post-update
      msg="Yay! Cat-Cord just updated Discord to $latest in the background. 🐱✨
Restart Discord whenever you're ready and the fresh update will be all set!"
      if command -v zenity >/dev/null 2>&1; then
        zenity --info --title="Cat-Cord - update ready!" --text="$msg" --ok-label="Awesome!" 2>/dev/null || true
      elif command -v kdialog >/dev/null 2>&1; then
        kdialog --msgbox "$msg" --title "Cat-Cord - update ready!" 2>/dev/null || true
      elif command -v notify-send >/dev/null 2>&1; then
        notify-send "Cat-Cord - update ready! 🐱" "Discord $latest is installed. Restart Discord whenever you're ready for the good stuff." 2>/dev/null || true
      fi
      printf 'catcord: %s\n' "$msg" >&2
    else
      rm -f "$UPDATE_STAMP" 2>/dev/null
      run_hooks update-failed
    fi
  }

  spawn_bg_update >/dev/null 2>&1 &
fi

exec "$REAL" $PROXY_ARG "$@"
"##;

const CHANNELS: [&str; 4] = ["canary", "ptb", "development", "stable"];

// Runtime plugins: toggled in the installer/receipt and exported to
// the launcher through runtime.env (the runtime reads them).
struct RuntimePlugin {
    id: &'static str,
    env: &'static str,
    label: &'static str,
    description: &'static str,
    takes_value: bool,
}

const RUNTIME_PLUGINS: &[RuntimePlugin] = &[
    RuntimePlugin { id: "message-archive", env: "CATCORD_RUNTIME_MESSAGE_ARCHIVE", label: "Message Archive", description: "Save message events to JSONL.", takes_value: false },
    RuntimePlugin { id: "block-keywords", env: "CATCORD_RUNTIME_BLOCK_KEYWORDS", label: "Block Keywords", description: "Drop messages containing these keywords (comma separated).", takes_value: true },
    RuntimePlugin { id: "block-users", env: "CATCORD_RUNTIME_BLOCK_USERS", label: "Block Users", description: "Drop messages from these user ids (comma separated).", takes_value: true },
    RuntimePlugin { id: "keyword-notify", env: "CATCORD_RUNTIME_NOTIFY_KEYWORDS", label: "Keyword Notify", description: "Collect matching messages (comma separated).", takes_value: true },
    RuntimePlugin { id: "keep-deleted", env: "CATCORD_RUNTIME_KEEP_DELETED", label: "Keep Deleted Messages", description: "Keep deleted messages visible in chat.", takes_value: false },
    RuntimePlugin { id: "clean-links", env: "CATCORD_RUNTIME_CLEAN_LINKS", label: "Clean Links", description: "Strip tracking parameters from incoming links.", takes_value: false },
    RuntimePlugin { id: "voice-log", env: "CATCORD_RUNTIME_VOICE_LOG", label: "Voice Log", description: "Log voice state changes.", takes_value: false },
    RuntimePlugin { id: "relationship-log", env: "CATCORD_RUNTIME_RELATIONSHIP_LOG", label: "Relationship Log", description: "Log relationship removals and server removals.", takes_value: false },
    RuntimePlugin { id: "reaction-log", env: "CATCORD_RUNTIME_REACTION_LOG", label: "Reaction Log", description: "Log reaction events.", takes_value: false },
    RuntimePlugin { id: "session-log", env: "CATCORD_RUNTIME_SESSION_LOG", label: "Session Log", description: "Log READY and USER_UPDATE.", takes_value: false },
    RuntimePlugin { id: "member-log", env: "CATCORD_RUNTIME_MEMBER_LOG", label: "Member Log", description: "Log guild member joins and leaves.", takes_value: false },
    RuntimePlugin { id: "channel-log", env: "CATCORD_RUNTIME_CHANNEL_LOG", label: "Channel Log", description: "Log channel create/delete.", takes_value: false },
    RuntimePlugin { id: "presence-log", env: "CATCORD_RUNTIME_PRESENCE_LOG", label: "Presence Log", description: "Log presence updates (can be large).", takes_value: false },
    RuntimePlugin { id: "call-log", env: "CATCORD_RUNTIME_CALL_LOG", label: "Call Log", description: "Log call events.", takes_value: false },
    RuntimePlugin { id: "thread-log", env: "CATCORD_RUNTIME_THREAD_LOG", label: "Thread Log", description: "Log thread events.", takes_value: false },
    RuntimePlugin { id: "guild-log", env: "CATCORD_RUNTIME_GUILD_LOG", label: "Guild Log", description: "Log guild, channel and role changes.", takes_value: false },
    RuntimePlugin { id: "invite-log", env: "CATCORD_RUNTIME_INVITE_LOG", label: "Invite Log", description: "Log invite create/delete.", takes_value: false },
    RuntimePlugin { id: "interaction-log", env: "CATCORD_RUNTIME_INTERACTION_LOG", label: "Interaction Log", description: "Log interactions.", takes_value: false },
];

#[derive(Clone, Copy)]
struct BuiltinPlugin {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    kind: &'static str,
    default_enabled: bool,
}

const BUILTIN_PLUGINS: &[BuiltinPlugin] = &[
    BuiltinPlugin { id: "access-gate-unlock", name: "Access Gate Unlock", description: "Unlocks Discord Phoenix access checks (core).", kind: "patch", default_enabled: true },
    BuiltinPlugin { id: "experiments-unlock", name: "Experiments Unlock", description: "Shows the Experiments settings page.", kind: "patch", default_enabled: true },
    BuiltinPlugin { id: "telemetry-block", name: "Telemetry Block", description: "Blocks Sentry/analytics/telemetry endpoints.", kind: "patch", default_enabled: true },
    BuiltinPlugin { id: "background-updates", name: "Background Updates", description: "Silently updates Discord in background and prompts restart.", kind: "launcher", default_enabled: true },
    BuiltinPlugin { id: "catcord-self-update", name: "Cat-Cord Self Update", description: "Refreshes Cat-Cord tooling from GitHub releases.", kind: "launcher", default_enabled: true },
    BuiltinPlugin { id: "perf-profile", name: "Performance Profile", description: "Reduced-motion/animation profile.", kind: "setting", default_enabled: false },
    BuiltinPlugin { id: "no-cef", name: "No CEF", description: "Removes embedded Chromium (saves space, breaks webviews).", kind: "setting", default_enabled: false },
    BuiltinPlugin { id: "eq-advanced-permissions", name: "Advanced Permissions", description: "Uses Discord's full permissions editor instead of the simplified card.", kind: "prefs", default_enabled: false },
    BuiltinPlugin { id: "vc-always-animate", name: "Always Animate", description: "Forces emoji/sticker animations and GIF autoplay on.", kind: "prefs", default_enabled: false },
    BuiltinPlugin { id: "vc-streamer-mode-on-stream", name: "Streamer Mode", description: "Turns Streamer Mode on (hides personal info and invites).", kind: "prefs", default_enabled: false },
    BuiltinPlugin { id: "no-notification-sounds", name: "No Notification Sounds", description: "Mutes Discord's notification sounds (keeps visual notifications).", kind: "prefs", default_enabled: false },
    BuiltinPlugin { id: "no-overlay", name: "No Overlay", description: "Turns Discord's game overlay off.", kind: "prefs", default_enabled: false },
    BuiltinPlugin { id: "no-stream-attenuation", name: "No Stream Attenuation", description: "Keeps other audio at full volume while streaming.", kind: "prefs", default_enabled: false },
    BuiltinPlugin { id: "keep-stream-preview", name: "Keep Stream Preview", description: "Keeps your own stream preview running when Discord is unfocused.", kind: "prefs", default_enabled: false },
    BuiltinPlugin { id: "start-minimized", name: "Start Minimized", description: "Starts Discord minimized to the tray (key created if missing).", kind: "prefs", default_enabled: false },
    BuiltinPlugin { id: "minimize-to-tray", name: "Minimize to Tray", description: "Minimizing hides Discord to the tray (key created if missing).", kind: "prefs", default_enabled: false },
    BuiltinPlugin { id: "vc-volume-booster", name: "Volume Booster", description: "Raises voice output volume past 100%.", kind: "prefs", default_enabled: false },
    BuiltinPlugin { id: "eq-block-krisp", name: "Block Krisp", description: "Turns Krisp noise cancellation/suppression off (module may still load).", kind: "prefs", default_enabled: false },
    BuiltinPlugin { id: "vc-no-system-badge", name: "No System Badge", description: "Turns the taskbar/tray unread badge off.", kind: "prefs", default_enabled: false },
    BuiltinPlugin { id: "eq-no-nitro-upsell", name: "No Nitro Upsell", description: "Tells the client you have Nitro tier 2 (hides upsells, unlocks client-side premium UI).", kind: "prefs", default_enabled: false },
    BuiltinPlugin { id: "developer-options", name: "Developer Options", description: "Shows Discord's Developer Options settings page.", kind: "prefs", default_enabled: false },
];

const EXE_CANDIDATES: [&str; 4] = ["DiscordCanary", "DiscordDevelopment", "DiscordPTB", "Discord"];
const ICON: &[u8] = include_bytes!("../../assets/brand/catcord-halo-256.png");

const USAGE: &str = "\
catcord-patch - install Discord Phoenix (official Rust build) patched by Cat-Cord

USAGE:
    catcord-patch [--channel canary|ptb|development|stable]
                  [--install-dir DIR]
                  [--distro PATH]        use a local full.distro instead of downloading
                  [--no-experiments]     do not unlock the Experiments settings page
                  [--allow-telemetry]    do not block telemetry/crash-reporting uploads
                  [--no-cef]             also remove the embedded Chromium (~366 MB; breaks webview features like payments/apps)
                  [--no-update-check]    disable Discord update checks/background updates (also leaves Phoenix's own updater alone)
                  [--perf-profile]       reduce animations (reduced motion, no gif/emoji/sticker autoplay)
                  [--disable-plugin ID]  disable a built-in plugin (can be repeated)
                  [--enable-plugin ID]   enable a built-in plugin (can be repeated)
                  [--plugin-config FILE] read plugin enable/disable map from JSON
                  [--prefetch]           download and verify the latest build into the cache only
                  [--proxy]              route Discord through the Cat-Cord proxy (fakeNitro emoji links)
                  [--proxy-transform ID] enable one proxy transform (can be repeated)
                  [--runtime-plugin ID[=VALUE]] enable a runtime plugin (can be repeated)
    catcord-patch --version
    catcord-patch --check-update [--json]
    catcord-patch --locate STRING --binary PATH
    catcord-patch --disasm ADDR --binary PATH [--len BYTES]
    catcord-patch --self-update
    catcord-patch --list-plugins [--json]
    catcord-patch --list-runtime-plugins [--json]
    catcord-patch --install-plugin DIR
    catcord-patch --remove-plugin ID
    catcord-patch --apply-pref-plugin ID
    catcord-patch --uninstall [--install-dir DIR]
    catcord-patch --help

Defaults: --channel canary (nightly), --install-dir ~/.local/share/catcord-phoenix
          Experiments unlock on (the page, not every test feature inside it)
          Telemetry blocking on (strict: overrides in-app settings and env vars)
          Update check on launch on (outdated builds are updated in the
          background and you get a cheerful restart prompt; CATCORD_SKIP_UPDATE_CHECK=1 bypasses)
";

struct Opts {
    channel: String,
    install_dir: PathBuf,
    distro: Option<PathBuf>,
    uninstall: bool,
    experiments: bool,
    telemetry: bool,
    cef: bool,
    update_check: bool,
    self_update: bool,
    perf_profile: bool,
    pref_plugins: Vec<String>,
    prefetch: bool,
    proxy: bool,
    proxy_transforms: Vec<String>,
    runtime_plugins: Vec<(String, String)>,
}

struct Manifest {
    version: String,
    sha256: String,
    size: u64,
    url: String,
}

fn print_plugins() {
    println!("Cat-Cord built-in plugins:\n");
    for p in BUILTIN_PLUGINS {
        let state = if p.default_enabled { "enabled" } else { "disabled" };
        println!("- {} ({}, {}, default: {})", p.id, p.name, p.kind, state);
        println!("  {}", p.description);
    }
    println!("\nUse --disable-plugin <id> / --enable-plugin <id> when installing.");
    match hook_plugin_dir() {
        Ok(dir) if dir.is_dir() => {
            let mut installed: Vec<String> = fs::read_dir(&dir)
                .map(|entries| {
                    entries
                        .filter_map(|e| e.ok())
                        .filter(|e| e.path().join("hook.sh").is_file())
                        .filter_map(|e| e.file_name().into_string().ok())
                        .collect()
                })
                .unwrap_or_default();
            installed.sort();
            if installed.is_empty() {
                println!("\nNo hook plugins installed (--install-plugin <dir>).");
            } else {
                println!("\nHook plugins installed in {}:", dir.display());
                for id in installed {
                    println!("- {id}");
                }
            }
        }
        _ => {}
    }
}

fn print_plugins_json() {
    let mut items = Vec::new();
    for p in BUILTIN_PLUGINS {
        items.push(serde_json::json!({
            "id": p.id,
            "name": p.name,
            "description": p.description,
            "kind": p.kind,
            "defaultEnabled": p.default_enabled,
            "source": "builtin",
        }));
    }
    if let Ok(dir) = hook_plugin_dir() {
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.filter_map(|e| e.ok()) {
                let manifest = e.path().join("plugin.json");
                let Ok(text) = fs::read_to_string(&manifest) else { continue };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
                items.push(serde_json::json!({
                    "id": v.get("id").cloned().unwrap_or(serde_json::json!(e.file_name().to_string_lossy())),
                    "name": v.get("name").cloned().unwrap_or(serde_json::json!(null)),
                    "description": v.get("description").cloned().unwrap_or(serde_json::json!(null)),
                    "kind": "hook",
                    "defaultEnabled": v.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true),
                    "source": "hook",
                }));
            }
        }
    }
    println!("{}", serde_json::to_string_pretty(&items).unwrap_or_else(|_| "[]".into()));
}

fn plugin_data_dir() -> Result<PathBuf> {
    if let Some(x) = std::env::var_os("XDG_DATA_HOME") {
        if !x.is_empty() {
            return Ok(PathBuf::from(x).join("catcord/plugins"));
        }
    }
    Ok(home()?.join(".local/share/catcord/plugins"))
}

fn hook_plugin_dir() -> Result<PathBuf> {
    plugin_data_dir()
}

// Hook plugins are small folders (plugin.json + hook.sh) run by the
// launcher wrapper at pre-launch / post-update / update-failed.
fn install_hook_plugin(src: &Path) -> Result<String> {
    let manifest_path = src.join("plugin.json");
    let hook_path = src.join("hook.sh");
    if !manifest_path.is_file() {
        return Err(format!("{} has no plugin.json", src.display()).into());
    }
    if !hook_path.is_file() {
        return Err(format!("{} has no hook.sh", src.display()).into());
    }
    let manifest: serde_json::Value = serde_json::from_str(&fs::read_to_string(&manifest_path)?)?;
    let id = manifest
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .ok_or("plugin.json needs an 'id' of letters, digits, '-' or '_'")?
        .to_string();
    let dest = hook_plugin_dir()?.join(&id);
    if dest.exists() {
        fs::remove_dir_all(&dest)?;
    }
    fs::create_dir_all(&dest)?;
    fs::copy(&manifest_path, dest.join("plugin.json"))?;
    fs::copy(&hook_path, dest.join("hook.sh"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dest.join("hook.sh"), fs::Permissions::from_mode(0o755))?;
    }
    Ok(id)
}

fn remove_hook_plugin(id: &str) -> Result<()> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(format!("invalid plugin id '{id}'").into());
    }
    let dest = hook_plugin_dir()?.join(id);
    if !dest.is_dir() {
        return Err(format!("hook plugin '{id}' is not installed").into());
    }
    fs::remove_dir_all(&dest)?;
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print!("{USAGE}");
        return;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("catcord-patch {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--locate") {
        let Some(needle) = args.get(i + 1) else {
            eprintln!("catcord-patch: --locate needs a string");
            std::process::exit(1);
        };
        let Some(j) = args.iter().position(|a| a == "--binary") else {
            eprintln!("catcord-patch: --locate needs --binary PATH");
            std::process::exit(1);
        };
        let Some(path) = args.get(j + 1) else {
            eprintln!("catcord-patch: --binary needs a path");
            std::process::exit(1);
        };
        match locate(Path::new(path), needle) {
            Ok(()) => {}
            Err(e) => {
                eprintln!("catcord-patch: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--disasm") {
        let Some(addr) = args.get(i + 1).and_then(|a| {
            u64::from_str_radix(a.trim_start_matches("0x"), 16).ok()
        }) else {
            eprintln!("catcord-patch: --disasm needs a hex address");
            std::process::exit(1);
        };
        let Some(j) = args.iter().position(|a| a == "--binary") else {
            eprintln!("catcord-patch: --disasm needs --binary PATH");
            std::process::exit(1);
        };
        let Some(path) = args.get(j + 1) else {
            eprintln!("catcord-patch: --binary needs a path");
            std::process::exit(1);
        };
        let len = args
            .iter()
            .position(|a| a == "--len")
            .and_then(|k| args.get(k + 1))
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(512);
        match disasm(Path::new(path), addr, len) {
            Ok(()) => {}
            Err(e) => {
                eprintln!("catcord-patch: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--check-update") {
        let json = args.iter().any(|a| a == "--json");
        match check_update(json) {
            Ok(()) => {}
            Err(e) => {
                eprintln!("catcord-patch: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--self-update") {
        match self_update() {
            Ok(()) => {}
            Err(e) => {
                eprintln!("catcord-patch: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--list-runtime-plugins") {
        if args.iter().any(|a| a == "--json") {
            let items: Vec<serde_json::Value> = RUNTIME_PLUGINS
                .iter()
                .map(|p| {
                    serde_json::json!({
                        "id": p.id,
                        "label": p.label,
                        "description": p.description,
                        "takesValue": p.takes_value,
                        "env": p.env,
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&items).unwrap());
        } else {
            for p in RUNTIME_PLUGINS {
                println!("- {} ({}): {}", p.id, p.label, p.description);
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--list-plugins") {
        if args.iter().any(|a| a == "--json") {
            print_plugins_json();
        } else {
            print_plugins();
        }
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--install-plugin") {
        let Some(dir) = args.get(i + 1) else {
            eprintln!("catcord-patch: --install-plugin needs a directory");
            std::process::exit(1);
        };
        match install_hook_plugin(Path::new(dir)) {
            Ok(id) => println!("installed hook plugin: {id}"),
            Err(e) => {
                eprintln!("catcord-patch: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--apply-pref-plugin") {
        let Some(id) = args.get(i + 1) else {
            eprintln!("catcord-patch: --apply-pref-plugin needs a plugin id");
            std::process::exit(1);
        };
        apply_named_pref_plugin(id);
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--remove-plugin") {
        let Some(id) = args.get(i + 1) else {
            eprintln!("catcord-patch: --remove-plugin needs a plugin id");
            std::process::exit(1);
        };
        match remove_hook_plugin(id) {
            Ok(()) => println!("removed hook plugin: {id}"),
            Err(e) => {
                eprintln!("catcord-patch: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    // Plugin management on its own is not an install: apply the
    // toggles and stop instead of downloading/repatching Phoenix.
    if only_plugin_management(&args) {
        match parse_args(&args) {
            Ok(_) => return,
            Err(e) => {
                eprintln!("catcord-patch: {e}");
                std::process::exit(1);
            }
        }
    }
    match parse_args(&args) {
        Ok(opts) if opts.prefetch => {
            if let Err(e) = prefetch_distro(&opts.channel) {
                eprintln!("catcord-patch: {e}");
                std::process::exit(1);
            }
        }
        Ok(opts) => {
            if let Err(e) = run(opts) {
                eprintln!("catcord-patch: {e}");
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("catcord-patch: {e}");
            std::process::exit(1);
        }
    }
}

// True when every argument is a plugin-management flag or its value.
fn only_plugin_management(args: &[String]) -> bool {
    !args.is_empty()
        && args.iter().enumerate().all(|(i, a)| {
            matches!(
                a.as_str(),
                "--enable-plugin" | "--disable-plugin" | "--plugin-config" | "--proxy-transform" | "--runtime-plugin"
            ) || (i > 0
                && matches!(
                    args[i - 1].as_str(),
                    "--enable-plugin" | "--disable-plugin" | "--plugin-config" | "--proxy-transform" | "--runtime-plugin"
                ))
        })
}

fn parse_args(args: &[String]) -> Result<Opts> {
    let mut opts = Opts {
        channel: "canary".to_string(),
        install_dir: default_install_dir()?,
        distro: None,
        uninstall: false,
        experiments: true,
        telemetry: true,
        cef: true,
        update_check: true,
        self_update: true,
        perf_profile: false,
        pref_plugins: Vec::new(),
        prefetch: false,
        proxy: false,
        proxy_transforms: Vec::new(),
        runtime_plugins: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--channel" => {
                i += 1;
                let v = args.get(i).ok_or("--channel needs a value")?;
                if !CHANNELS.contains(&v.as_str()) {
                    return Err(format!("unknown channel '{v}' (expected one of {})", CHANNELS.join(", ")).into());
                }
                opts.channel = v.clone();
            }
            "--install-dir" => {
                i += 1;
                opts.install_dir = PathBuf::from(args.get(i).ok_or("--install-dir needs a value")?);
            }
            "--distro" => {
                i += 1;
                opts.distro = Some(PathBuf::from(args.get(i).ok_or("--distro needs a value")?));
            }
            "--uninstall" => opts.uninstall = true,
            "--no-experiments" => opts.experiments = false,
            "--allow-telemetry" => opts.telemetry = false,
            "--no-cef" => opts.cef = false,
            "--no-update-check" => opts.update_check = false,
            "--perf-profile" => opts.perf_profile = true,
            "--prefetch" => opts.prefetch = true,
            "--proxy" => opts.proxy = true,
            "--proxy-transform" => {
                i += 1;
                let id = args.get(i).ok_or("--proxy-transform needs an id")?;
                opts.proxy_transforms.push(id.clone());
            }
            "--runtime-plugin" => {
                i += 1;
                let spec = args.get(i).ok_or("--runtime-plugin needs an id or id=value")?;
                let (id, value) = match spec.split_once('=') {
                    Some((id, v)) => (id.to_string(), v.to_string()),
                    None => (spec.clone(), "1".to_string()),
                };
                let Some(plugin) = RUNTIME_PLUGINS.iter().find(|p| p.id == id) else {
                    return Err(format!("unknown runtime plugin '{id}' (run --list-runtime-plugins)").into());
                };
                if plugin.takes_value && value == "1" {
                    return Err(format!("runtime plugin '{id}' needs a value ({id}=...)").into());
                }
                opts.runtime_plugins.retain(|(existing, _)| existing != &id);
                opts.runtime_plugins.push((id, value));
            }
            "--disable-plugin" => {
                i += 1;
                let id = args.get(i).ok_or("--disable-plugin needs a plugin id")?;
                apply_plugin_toggle(&mut opts, id, false)?;
            }
            "--enable-plugin" => {
                i += 1;
                let id = args.get(i).ok_or("--enable-plugin needs a plugin id")?;
                apply_plugin_toggle(&mut opts, id, true)?;
            }
            "--plugin-config" => {
                i += 1;
                let p = args.get(i).ok_or("--plugin-config needs a file path")?;
                apply_plugin_config(&mut opts, Path::new(p))?;
            }
            other => return Err(format!("unknown argument '{other}'\n\n{USAGE}").into()),
        }
        i += 1;
    }
    Ok(opts)
}

fn apply_plugin_toggle(opts: &mut Opts, id: &str, enabled: bool) -> Result<()> {
    if !BUILTIN_PLUGINS.iter().any(|p| p.id == id) {
        // Installed hook plugins are toggled in their own manifest.
        if let Ok(dir) = hook_plugin_dir() {
            let manifest = dir.join(id).join("plugin.json");
            if manifest.is_file() {
                let mut v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&manifest)?)?;
                v["enabled"] = serde_json::json!(enabled);
                fs::write(&manifest, serde_json::to_string_pretty(&v)? + "\n")?;
                let state = if enabled { "enabled" } else { "disabled" };
                println!("hook plugin {state}: {id}");
                return Ok(());
            }
        }
        return Err(format!("unknown plugin '{id}' (run --list-plugins)").into());
    }
    if BUILTIN_PLUGINS.iter().any(|p| p.id == id && p.kind == "prefs") {
        opts.pref_plugins.retain(|x| x != id);
        if enabled {
            opts.pref_plugins.push(id.to_string());
        }
        let state = if enabled { "enabled" } else { "disabled" };
        println!("plugin {state}: {id}");
        return Ok(());
    }
    match id {
        "access-gate-unlock" => {
            if !enabled {
                return Err("access-gate-unlock is required and cannot be disabled".into());
            }
        }
        "experiments-unlock" => opts.experiments = enabled,
        "telemetry-block" => opts.telemetry = enabled,
        "background-updates" => opts.update_check = enabled,
        "catcord-self-update" => opts.self_update = enabled,
        "perf-profile" => opts.perf_profile = enabled,
        "no-cef" => opts.cef = !enabled, // plugin enabled => remove cef
        _ => {}
    }
    let state = if enabled { "enabled" } else { "disabled" };
    println!("plugin {state}: {id}");
    Ok(())
}

fn apply_plugin_config(opts: &mut Opts, path: &Path) -> Result<()> {
    let text = fs::read_to_string(path)?;
    let v: serde_json::Value = serde_json::from_str(&text)?;
    let obj = v.as_object().ok_or("plugin config must be a JSON object")?;
    for (id, val) in obj {
        let enabled = val.as_bool().ok_or_else(|| format!("plugin '{id}' value must be true/false"))?;
        apply_plugin_toggle(opts, id, enabled)?;
    }
    Ok(())
}

// Downloads and verifies the latest Phoenix distro for `channel` into
// the cache (reusing a verified copy) and returns its version and path.
fn ensure_distro(channel: &str, cache_dir: &Path) -> Result<(String, PathBuf)> {
    let m = fetch_manifest(channel)?;
    println!("Phoenix {} channel {} ({})", channel, m.version, m.url);
    check_url_allowed(&m.url)?;
    let path = cache_dir.join(format!("{channel}-{}.distro", m.version));
    if !path.exists() || sha256_file(&path)? != m.sha256 {
        download(&m.url, &path)?;
    } else {
        println!("cached distro already present and verified");
    }
    let sha = sha256_file(&path)?;
    if sha != m.sha256 {
        return Err(format!("SHA-256 mismatch for {}: got {sha}, manifest says {}; refusing to use it", path.display(), m.sha256).into());
    }
    if m.size > 0 && fs::metadata(&path)?.len() != m.size {
        return Err("size mismatch against manifest; refusing to use it".into());
    }
    println!("verified SHA-256 {sha}");
    Ok((m.version, path))
}

// --prefetch: warm the cache while Discord is still running, so the
// actual update after it closes only has to unpack and patch.
fn prefetch_distro(channel: &str) -> Result<()> {
    let cache_dir = home()?.join(".cache/catcord-phoenix");
    fs::create_dir_all(&cache_dir)?;
    let (version, path) = ensure_distro(channel, &cache_dir)?;
    println!("prefetched Phoenix {version} to {} (nothing installed)", path.display());
    Ok(())
}

// --disasm: prints instructions at a virtual address, annotating
// RIP-relative references with the bytes they point at.
fn disasm(binary: &Path, start: u64, len: usize) -> Result<()> {
    use iced_x86::{Decoder, DecoderOptions, Formatter, Instruction, IntelFormatter, OpKind};
    let file = fs::File::open(binary)?;
    let bin = Bin::open(file).ok_or("not a parseable ELF binary")?;
    // GOT slot -> target, so `call qword ptr [rip+slot]` can show what
    // it calls (cross-crate Rust calls go through these).
    let mut reloc_map: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
    if let Some(rela) = section_by_name(&bin.secs, ".rela.dyn") {
        let mut roff = rela.off;
        let end = rela.off + rela.size;
        while roff + 24 <= end {
            let mut e = [0u8; 24];
            if bin.read_at(roff, &mut e).is_none() { break; }
            let r_offset = u64::from_le_bytes(e[0..8].try_into().unwrap());
            let r_info = u64::from_le_bytes(e[8..16].try_into().unwrap());
            let r_addend = i64::from_le_bytes(e[16..24].try_into().unwrap());
            if r_info & 0xffff_ffff == 8 {
                reloc_map.insert(r_offset, r_addend as u64);
            }
            roff += 24;
        }
    }
    let off = va_to_off(&bin.secs, start).ok_or("address is not in a mapped section")?;
    let mut code = vec![0u8; len];
    bin.read_at(off as u64, &mut code);
    let mut decoder = Decoder::with_ip(64, &code, start, DecoderOptions::NONE);
    let mut instr = Instruction::default();
    let mut fmt = IntelFormatter::new();
    let mut out = String::new();
    while decoder.can_decode() {
        decoder.decode_out(&mut instr);
        if instr.is_invalid() {
            println!("{:#x}: (invalid)", instr.ip());
            break;
        }
        out.clear();
        fmt.format(&instr, &mut out);
        let mut note = String::new();
        let mem_op = (0..instr.op_count()).find(|i| instr.op_kind(*i as u32) == OpKind::Memory);
        if let Some(mem_op) = mem_op {
            let base = instr.memory_base();
            if base == iced_x86::Register::RIP {
                let target = instr.ip_rel_memory_address();
                if let Some(toff) = va_to_off(&bin.secs, target) {
                    let mut buf = [0u8; 48];
                    if bin.read_at(toff as u64, &mut buf).is_some() {
                        let printable: String = buf
                            .iter()
                            .take_while(|b| **b != 0)
                            .map(|b| if b.is_ascii_graphic() || *b == b' ' { *b as char } else { '.' })
                            .collect();
                        note = format!("  ; {target:#x} \"{printable}\"");
                    }
                } else {
                    note = format!("  ; {target:#x}");
                }
                if let Some(dest) = reloc_map.get(&target) {
                    note.push_str(&format!(" -> {dest:#x}"));
                }
            }
        }
        println!("{:#x}: {out}{note}", instr.ip());
    }
    Ok(())
}

// --locate: finds a string in .rodata and the functions whose code
// references it. Rust panic Location records keep source paths, so a
// path like "ops/messages.rs" anchors the functions of that module.
fn locate(binary: &Path, needle: &str) -> Result<()> {
    let file = fs::File::open(binary)?;
    let bin = Bin::open(file).ok_or("not a parseable ELF binary")?;
    // "0xADDR" locates a code/data address instead of a string:
    // useful for following vtable entries and function pointers.
    let targets: HashSet<u64> = if let Some(hex) = needle.strip_prefix("0x") {
        let addr = u64::from_str_radix(hex, 16)?;
        println!("address target {addr:#x}");
        HashSet::from([addr])
    } else {
        let rodata = section_by_name(&bin.secs, ".rodata").ok_or("binary has no .rodata")?;
        let hits = bin.find_all_in_range(rodata.off, rodata.size, needle.as_bytes());
        if hits.is_empty() {
            println!("'{needle}' not found in .rodata");
            return Ok(());
        }
        let targets: HashSet<u64> = hits.iter().map(|h| rodata.addr + *h as u64).collect();
        println!("'{needle}': {} occurrence(s) in .rodata", hits.len());
        for t in &targets {
            println!("  string at {t:#x}");
        }
        targets
    };
    // Rust stores panic Locations in data as {file_ptr, line, col}, so the
    // string is referenced from data tables, not directly from code. In a
    // PIE those pointers are RELATIVE relocations: the slot is zero in the
    // file and the address lives in the relocation addend.
    let mut targets = targets;
    let mut reloc_map: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
    if let Some(rela) = section_by_name(&bin.secs, ".rela.dyn") {
        // Every RELATIVE relocation: slot VA -> addend (the address it
        // will point at once the loader applies it).
        let mut relocs: Vec<(u64, u64)> = Vec::new();
        let mut off = rela.off;
        let end = rela.off + rela.size;
        while off + 24 <= end {
            let mut e = [0u8; 24];
            if bin.read_at(off, &mut e).is_none() {
                break;
            }
            let r_offset = u64::from_le_bytes(e[0..8].try_into().unwrap());
            let r_info = u64::from_le_bytes(e[8..16].try_into().unwrap());
            let r_addend = i64::from_le_bytes(e[16..24].try_into().unwrap());
            if r_info & 0xffff_ffff == 8 {
                relocs.push((r_offset, r_addend as u64));
            }
            off += 24;
        }
        // The stored pointer is to the start of the whole path literal,
        // and the needle may be a suffix of it, so accept any relocation
        // addend within the preceding few hundred bytes. Both the addend
        // (the string) and the slot address (what code references) are
        // interesting.
        let hits: Vec<u64> = targets.iter().copied().collect();
        let mut found = 0usize;
        for (slot, addend) in &relocs {
            if hits.iter().any(|h| *h >= *addend && *h - *addend < 400) {
                targets.insert(*slot);
                targets.insert(*addend);
                found += 1;
            }
        }
        // Chase the pointer chain a couple of levels deeper: a vtable
        // entry is reached through the vtable pointer stored elsewhere.
        for _ in 0..2 {
            let next: Vec<u64> = relocs
                .iter()
                .filter(|(_, addend)| targets.contains(addend))
                .map(|(slot, _)| *slot)
                .collect();
            if next.is_empty() {
                break;
            }
            for slot in next {
                targets.insert(slot);
            }
        }
        println!("  {found} pointer relocation(s) in .rela.dyn (of {} RELATIVE)", relocs.len());
        reloc_map = relocs.into_iter().collect();
    }
    for sec in &bin.secs {
        if sec.name != ".data.rel.ro" && sec.name != ".data" {
            continue;
        }
        let slots = bin.pointers_to_in_range(sec.addr, sec.off, sec.size, &targets);
        for slot in &slots {
            targets.insert(*slot);
        }
        println!("  {} pointer slot(s) in {}", slots.len(), sec.name);
    }
    let text = section_by_name(&bin.secs, ".text").ok_or("binary has no .text")?;
    let refs = bin.lea_refs(text, &targets);
    if refs.is_empty() {
        println!("no direct code references (it may only be used through data tables)");
        return Ok(());
    }
    let eh = EhHdr::new(&bin);
    let mut funcs: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    let mut sizes: BTreeMap<u64, u64> = BTreeMap::new();
    for (pc, _target) in refs {
        let found = eh.as_ref().and_then(|e| e.find(&bin, pc));
        let func = found.map(|(start, _)| start).unwrap_or(0);
        if let Some((start, end)) = found {
            sizes.insert(start, end.saturating_sub(start));
        }
        funcs.entry(func).or_default().push(pc);
    }
    println!("{} referencing function(s):", funcs.len());
    let func_targets: HashSet<u64> = funcs.keys().copied().filter(|f| *f != 0).collect();
    let mut calls = bin.call_refs(text, &func_targets);
    calls.extend(bin.indirect_call_refs(text, &reloc_map, &func_targets));
    println!("  {} direct + indirect call site(s)", calls.len());
    let mut callers: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    for (pc, target) in calls {
        let caller = eh.as_ref().and_then(|e| e.find(&bin, pc)).map(|(start, _)| start).unwrap_or(0);
        callers.entry(target).or_default().insert(caller);
    }
    for (func, pcs) in funcs {
        let label = if func == 0 {
            "unknown (no .eh_frame_hdr)".to_string()
        } else {
            format!("{func:#x} ({} bytes)", sizes.get(&func).copied().unwrap_or(0))
        };
        let called_by = callers.get(&func).map(|c| {
            c.iter().map(|f| format!("{f:#x}")).collect::<Vec<_>>().join(", ")
        });
        match called_by {
            Some(c) => println!(
                "  function {label}: {} ref(s) at {} | called by {c}",
                pcs.len(),
                pcs.iter().map(|p| format!("{p:#x}")).collect::<Vec<_>>().join(", ")
            ),
            None => println!(
                "  function {label}: {} ref(s) at {} | no direct calls",
                pcs.len(),
                pcs.iter().map(|p| format!("{p:#x}")).collect::<Vec<_>>().join(", ")
            ),
        }
    }
    Ok(())
}

fn run(opts: Opts) -> Result<()> {
    if opts.uninstall {
        return uninstall(&opts.install_dir);
    }

    let cache_dir = home()?.join(".cache/catcord-phoenix");
    fs::create_dir_all(&cache_dir)?;

    let (version, distro_path) = match &opts.distro {
        Some(p) => (String::from("local file"), p.clone()),
        None => ensure_distro(&opts.channel, &cache_dir)?,
    };

    let staging = fresh_dir(&opts.install_dir.with_extension("staging"))?;
    unpack(&distro_path, &staging)?;
    let app_root = find_app_root(&staging)?;
    if opts.install_dir.exists() {
        println!("replacing existing install at {}", opts.install_dir.display());
        fs::remove_dir_all(&opts.install_dir)?;
    }
    fs::rename(&app_root, &opts.install_dir)?;
    let _ = fs::remove_dir_all(&staging);
    if opts.distro.is_none() {
        // Old full distros pile up (~334 MB each); keep only the one
        // just used once the install has succeeded.
        prune_distro_cache(&cache_dir, &distro_path);
    }

    let exe_rel = find_main_exe_rel(&opts.install_dir)
        .ok_or_else(|| format!("{} does not contain a recognizable Phoenix executable", opts.install_dir.display()))?;
    let bin = opts.install_dir.join(&exe_rel);
    // Stream the binary in chunks (Bin) instead of loading it into
    // RAM: peak memory stays at chunk size, not file size.
    let bin_file = fs::OpenOptions::new().read(true).write(true).open(&bin)?;
    let mut magic = [0u8; 4];
    if read_exact_at(&bin_file, 0, &mut magic).is_some() && &magic == b"\x7fELF" {
        let Some(bin_data) = Bin::open(bin_file) else {
            return Err(format!("{} does not look like an ELF binary; refusing to patch", bin.display()).into());
        };
        apply_gate_patch_data(&bin_data, &version)?;
        if opts.experiments {
            apply_experiments_patch_data(&bin_data);
        } else {
            println!("skipping experiments patch (--no-experiments)");
        }
        if opts.telemetry {
            apply_telemetry_patch_data(&bin_data);
        } else {
            println!("skipping telemetry block (--allow-telemetry)");
        }
        if opts.update_check {
            apply_updater_block_data(&bin_data);
        } else {
            println!("skipping updater block (--no-update-check)");
        }
        drop(bin_data);
    } else {
        // Windows (PE) / macOS (Mach-O) build: structural ELF
        // finders cannot run; try the byte-pattern gate patch only.
        println!("warning: binary is not ELF (Windows/macOS build); structural patches unavailable, trying byte-pattern gate patch only");
        let len = bin_file.metadata()?.len();
        apply_gate_pattern(&bin_file, len, &version)?;
        println!("warning: experiments patch skipped (non-ELF build)");
        println!("warning: telemetry block skipped (non-ELF build)");
        println!("warning: update check skipped (non-ELF build)");
        drop(bin_file);
    }
    if !opts.cef {
        remove_cef_module(&opts.install_dir);
    }
    let exe = make_executable(&opts.install_dir, &exe_rel)?;
    // Launch wrapper (Linux layout only): keeps the real binary as
    // discord-phoenix.catcord-real and handles outdated launches by
    // starting Discord now and updating silently in the background.
    // The desktop entry and receipt still point at bin/discord-phoenix (the wrapper).
    let want_wrapper = opts.update_check && exe_rel == Path::new("bin/discord-phoenix");
    if want_wrapper {
        install_launcher_wrapper(&opts.install_dir, &exe_rel)?;
    } else if opts.update_check {
        println!("warning: update-check launcher unavailable for this layout ({}); skipped", exe_rel.display());
    }
    write_desktop_entry(&opts.install_dir, &exe)?;
    // Install receipt for the Cat-Cord Installer UI: what version,
    // which channel, which options were applied, and when.
    let installed_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let plugins_state = serde_json::json!({
        "access-gate-unlock": true,
        "experiments-unlock": opts.experiments,
        "telemetry-block": opts.telemetry,
        "background-updates": opts.update_check,
        "catcord-self-update": opts.self_update,
        "perf-profile": opts.perf_profile,
        "no-cef": !opts.cef,
    });
    let receipt = serde_json::json!({
        "version": version,
        "channel": opts.channel,
        "experiments": opts.experiments,
        "telemetry_blocked": opts.telemetry,
        "cef_removed": !opts.cef,
        "update_check": opts.update_check,
        "perf_profile": opts.perf_profile,
        "plugins": plugins_state,
        "pref_plugins": opts.pref_plugins,
        "proxy": opts.proxy,
        "proxy_transforms": opts.proxy_transforms,
        "runtime_plugins": opts.runtime_plugins.iter().cloned().collect::<BTreeMap<_, _>>(),
        "exe": exe.to_string_lossy(),
        "installed_at": installed_at,
    });
    if let Err(e) = fs::write(
        opts.install_dir.join(".catcord-install.json"),
        serde_json::to_string_pretty(&receipt).unwrap() + "\n",
    ) {
        println!("warning: could not write install receipt: {e}");
    }
    // runtime.env: what the launcher exports for the runtime plugins.
    if let Ok(dir) = hook_plugin_dir() {
        if let Some(base) = dir.parent() {
            let _ = fs::create_dir_all(base);
            let mut lines = String::new();
            for (id, value) in &opts.runtime_plugins {
                if let Some(plugin) = RUNTIME_PLUGINS.iter().find(|p| p.id == id) {
                    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
                    lines.push_str(&format!("{}=\"{escaped}\"\n", plugin.env));
                }
            }
            if let Err(e) = fs::write(base.join("runtime.env"), lines) {
                println!("warning: could not write runtime.env: {e}");
            }
        }
    }

    if opts.perf_profile {
        apply_perf_profile();
    }
    for id in &opts.pref_plugins {
        apply_named_pref_plugin(id);
    }

    println!("\nInstalled patched Phoenix {version} to {}", opts.install_dir.display());
    println!("Launch it with: {}", opts.install_dir.join(&exe).display());
    Ok(())
}

// Compares dotted numeric versions; missing components count as 0.
fn version_lt_str(a: &str, b: &str) -> bool {
    let pa: Vec<u64> = a.split('.').map(|x| x.parse().unwrap_or(0)).collect();
    let pb: Vec<u64> = b.split('.').map(|x| x.parse().unwrap_or(0)).collect();
    for i in 0..pa.len().max(pb.len()) {
        let x = pa.get(i).copied().unwrap_or(0);
        let y = pb.get(i).copied().unwrap_or(0);
        if x != y {
            return x < y;
        }
    }
    false
}

// Fetches the latest GitHub release as JSON.
fn latest_release() -> Result<serde_json::Value> {
    let url = "https://api.github.com/repos/ExaBitX/Cat-Cord/releases/latest";
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", "10", url])
        .output()
        .map_err(|e| format!("could not run curl (install curl?): {e}"))?;
    if !out.status.success() {
        return Err("could not fetch the latest Cat-Cord release from GitHub".into());
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    if v["tag_name"].as_str().unwrap_or("").is_empty() {
        return Err("latest release has no tag_name".into());
    }
    Ok(v)
}

fn release_tag(v: &serde_json::Value) -> String {
    v["tag_name"].as_str().unwrap_or("").trim().trim_start_matches('v').to_string()
}

// Compares this build against the latest GitHub release.
fn check_update(json: bool) -> Result<()> {
    let v = latest_release()?;
    let tag = release_tag(&v);
    let current = env!("CARGO_PKG_VERSION");
    let update = version_lt_str(current, &tag);
    if json {
        println!("{}", serde_json::json!({
            "current": current,
            "latest": tag,
            "update": update,
        }));
    } else if update {
        println!("update available: {current} -> {tag}");
        println!("https://github.com/ExaBitX/Cat-Cord/releases/latest");
    } else {
        println!("up to date: {current} (latest release: {tag})");
    }
    Ok(())
}

// Where the launcher wrapper keeps the self-updated tooling.
fn tooling_dir() -> Result<PathBuf> {
    let data = match std::env::var_os("XDG_DATA_HOME") {
        Some(x) if !x.is_empty() => PathBuf::from(x),
        _ => home()?.join(".local/share"),
    };
    Ok(data.join("catcord/tooling"))
}

// --self-update: actually replace the Cat-Cord tooling with the
// latest release binaries (the same files the launcher refreshes).
fn self_update() -> Result<()> {
    let v = latest_release()?;
    let tag = release_tag(&v);
    let current = env!("CARGO_PKG_VERSION");
    if !version_lt_str(current, &tag) {
        println!("already up to date: {current} (latest release: {tag})");
        return Ok(());
    }
    let os = if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    let assets = v["assets"].as_array().cloned().unwrap_or_default();
    let dir = tooling_dir()?;
    fs::create_dir_all(&dir)?;
    let suffix = if cfg!(target_os = "windows") { ".exe" } else { "" };
    let mut updated = 0;
    for name in ["catcord-patch", "catcord-installer"] {
        let asset = format!("{name}-{os}-{arch}{suffix}");
        let url = assets
            .iter()
            .find(|a| a["name"].as_str() == Some(asset.as_str()))
            .and_then(|a| a["browser_download_url"].as_str())
            .map(str::to_string);
        let Some(url) = url else {
            println!("warning: release has no asset '{asset}'; skipping {name}");
            continue;
        };
        let tmp = dir.join(format!("{name}.new"));
        download(&url, &tmp)?;
        let mut magic = [0u8; 4];
        let mut f = fs::File::open(&tmp)?;
        f.read_exact(&mut magic)?;
        drop(f);
        let ok = if cfg!(target_os = "windows") {
            &magic[..2] == b"MZ"
        } else {
            &magic == b"\x7fELF"
        };
        if !ok {
            let _ = fs::remove_file(&tmp);
            return Err(format!("downloaded {asset} is not a valid executable; refusing to install it").into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
        }
        fs::rename(&tmp, dir.join(format!("{name}{suffix}")))?;
        println!("updated {name} -> {tag}");
        updated += 1;
    }
    if updated == 0 {
        return Err(format!("no tooling assets for {os}-{arch} in release {tag}").into());
    }
    println!("Cat-Cord tooling updated in {} (restart Cat-Cord to use it)", dir.display());
    Ok(())
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".into())
}

fn default_install_dir() -> Result<PathBuf> {
    Ok(home()?.join(".local/share/catcord-phoenix"))
}

fn fetch_manifest(channel: &str) -> Result<Manifest> {
    let platform = if cfg!(target_os = "windows") {
        "win"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    let url = format!(
        "https://discord.com/api/updates/distributions/phoenix/manifests/latest?channel={channel}&platform={platform}&arch={arch}"
    );
    let out = Command::new("curl")
        .args(["-fsSL", "--retry", "3", &url])
        .output()
        .map_err(|e| format!("could not run curl (install curl?): {e}"))?;
    if !out.status.success() {
        return Err(format!("fetching the {} manifest failed (curl exit {})", channel, out.status).into());
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let full = &v["full"];
    let host_version = full["host_version"]
        .as_array()
        .ok_or("manifest has no full.host_version array")?;
    let version = host_version
        .iter()
        .filter_map(|n| n.as_u64())
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(".");
    if version.is_empty() {
        return Err("manifest host_version is empty".into());
    }
    Ok(Manifest {
        version,
        sha256: full["package_sha256"].as_str().ok_or("manifest has no package_sha256")?.to_string(),
        size: full["package_size"].as_u64().unwrap_or(0),
        url: full["url"].as_str().ok_or("manifest has no download url")?.to_string(),
    })
}

/// Only Discord's own package CDN may serve the build; a hostile or broken
/// manifest must not be able to point the download anywhere else.
fn check_url_allowed(url: &str) -> Result<()> {
    let rest = url.strip_prefix("https://").ok_or("download url is not https")?;
    let (host, path) = rest.split_once('/').ok_or("download url has no path")?;
    if host.ends_with(".dl2.discordapp.net") && path.starts_with("distro/phoenix/") {
        Ok(())
    } else {
        Err(format!("refusing download url outside Discord's package CDN: {url}").into())
    }
}

fn download(url: &str, dest: &Path) -> Result<()> {
    println!("downloading {url}\n  -> {}", dest.display());
    let status = Command::new("curl")
        .args(["-fSL", "--retry", "3", "--retry-delay", "2", "-o"])
        .arg(dest)
        .arg(url)
        .status()?;
    if !status.success() {
        return Err(format!("download failed (curl exit {status})").into());
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut f = fs::File::open(path)?;
    let mut buf = [0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn prune_distro_cache(cache_dir: &Path, keep: &Path) {
    let Ok(entries) = fs::read_dir(cache_dir) else { return };
    for entry in entries.flatten() {
        let p = entry.path();
        if p == keep || !p.is_file() || p.extension().map(|e| e != "distro").unwrap_or(true) {
            continue;
        }
        match fs::remove_file(&p) {
            Ok(()) => println!("cache: removed old distro {}", p.display()),
            Err(e) => println!("warning: could not remove {}: {e}", p.display()),
        }
    }
}

fn fresh_dir(path: &Path) -> Result<PathBuf> {
    if path.exists() {
        fs::remove_dir_all(path)?;
    }
    fs::create_dir_all(path)?;
    Ok(path.to_path_buf())
}

fn unpack(distro: &Path, staging: &Path) -> Result<()> {
    println!("unpacking {} (brotli tar)...", distro.display());
    let file = fs::File::open(distro)?;
    let decoder = brotli::Decompressor::new(file, 1 << 20);
    let mut archive = tar::Archive::new(decoder);
    archive.unpack(staging)?;
    Ok(())
}

// Main Phoenix executable relative to an install root, per
// platform layout (Linux: bin/discord-phoenix, Windows:
// Discord.exe at root, macOS: <App>.app/Contents/MacOS/<exe>).
fn find_main_exe_rel(base: &Path) -> Option<PathBuf> {
    for rel in ["bin/discord-phoenix", "Discord.exe", "DiscordDevelopment.exe", "DiscordPTB.exe"] {
        if base.join(rel).is_file() {
            return Some(PathBuf::from(rel));
        }
    }
    if let Ok(entries) = fs::read_dir(base) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().map(|e| e == "app").unwrap_or(false) {
                for name in ["Discord", "Discord Development", "Discord Canary", "Discord PTB"] {
                    let exe = p.join("Contents/MacOS").join(name);
                    if exe.is_file() {
                        if let Ok(rel) = exe.strip_prefix(base) {
                            return Some(rel.to_path_buf());
                        }
                    }
                }
            }
        }
    }
    None
}

fn find_app_root(staging: &Path) -> Result<PathBuf> {
    for cand in [staging.join("files"), staging.to_path_buf()] {
        if find_main_exe_rel(&cand).is_some() {
            return Ok(cand);
        }
    }
    Err(format!("{} does not look like a Phoenix build (no recognizable Phoenix executable)", staging.display()).into())
}

// Locate gate evaluator function starts: RELATIVE relocations whose
// addend is a phoenix-app-access experiment string give the
// definition slots ({ptr,len} slices in .data.rel.ro); code
// references those slots (or a struct field just before them, or a
// GOT slot pointing at them); the containing function's start (via
// .eh_frame_hdr) beginning with `push rbp` is an evaluator.
fn find_gate_evaluators(bin: &Bin) -> Option<Vec<u64>> {
    let secs = &bin.secs;
    let text = section_by_name(secs, ".text")?;
    let rodata = section_by_name(secs, ".rodata")?;
    let rela = section_by_name(secs, ".rela.dyn")?;
    // All 9 names share "phoenix-app-access" at offset 8, so one
    // search finds every candidate name start (pos - 8). Slot
    // validation below checks the full name bytes at each addend,
    // so stray substring occurrences are harmless.
    let mut str_vas: HashSet<u64> = HashSet::new();
    for pos in bin.find_all_in_range(rodata.off, rodata.size, b"phoenix-app-access") {
        if pos >= 8 {
            str_vas.insert(rodata.addr + (pos - 8) as u64);
        }
    }
    if str_vas.is_empty() {
        return None;
    }
    // Definition slots: RELATIVE relocations to an experiment string
    // whose length field matches a known experiment name at the
    // addend. Streamed in one rela pass; only the few matching
    // slots are kept. (Rust rodata strings are not NUL-terminated,
    // so match the stored length against the name bytes instead.)
    let mut slots: HashSet<u64> = HashSet::new();
    bin.scan_rela(rela, &mut |slot, info, add| {
        if info & 0xFFFF_FFFF != 8 || add < 0 {
            return true;
        }
        let addend = add as u64;
        if !str_vas.contains(&addend) {
            return true;
        }
        if let Some(len) = bin.qword_at_va(slot.wrapping_add(8)) {
            if GATE_EXPERIMENTS.iter().any(|name| {
                name.len() as u64 == len && bin.va_starts_with(addend, name)
            }) {
                slots.insert(slot);
            }
        }
        true
    });
    if slots.is_empty() {
        return None;
    }
    let image_end = secs.iter().filter(|s| s.flags & 2 != 0)
        .map(|s| s.addr.saturating_add(s.size)).max().unwrap_or(0);
    let is_data_ptr = |p: u64| (rodata.addr..image_end).contains(&p);
    // Struct fields just before a definition slot (16/32 bytes back
    // with a small length field and a data pointer), walking a chain.
    let mut targets: HashSet<u64> = slots.clone();
    for &slot in &slots {
        for step in [16u64, 32] {
            let Some(prev) = slot.checked_sub(step) else { break };
            let Some(len) = bin.qword_at_va(prev + 8) else { break };
            if !(1..=256).contains(&len) {
                break;
            }
            let ptr = bin.rela_addend_at(rela, prev)
                .or_else(|| bin.qword_at_va(prev)).unwrap_or(0);
            if !is_data_ptr(ptr) {
                break;
            }
            targets.insert(prev);
        }
    }
    // One GOT indirection level: relocation slots holding a
    // definition (or preceding-field) address.
    let mut got_targets: Vec<u64> = Vec::new();
    bin.scan_rela(rela, &mut |off_, info, add| {
        if info & 0xFFFF_FFFF == 8 && add >= 0 && targets.contains(&(add as u64)) {
            got_targets.push(off_);
        }
        true
    });
    targets.extend(got_targets);
    let eh = EhHdr::new(bin)?;
    let mut starts: BTreeSet<u64> = BTreeSet::new();
    for (pc, _) in bin.lea_refs(text, &targets) {
        let Some((start, _)) = eh.find(bin, pc) else { continue };
        if bin.va_starts_with(start, &[0x55, 0x41, 0x57]) || bin.va_starts_with(start, &RET_TRUE) {
            starts.insert(start);
        }
    }
    if starts.is_empty() { None } else { Some(starts.into_iter().collect()) }
}

fn apply_gate_patch_data(bin: &Bin, version: &str) -> Result<()> {
    // Structural search first (survives rebuilds); byte pattern below
    // is the fallback.
    if let Some(starts) = find_gate_evaluators(bin) {
        let mut applied = 0usize;
        for start in &starts {
            if let Some(off) = va_to_off(&bin.secs, *start) {
                if !bin.va_starts_with(*start, &RET_TRUE) {
                    bin.write_at(off as u64, &RET_TRUE)?;
                    applied += 1;
                }
            }
        }
        if applied > 0 {
            println!("gate patch applied to bin/discord-phoenix ({applied} evaluator(s))");
        } else {
            println!("gate patch already present");
        }
        return Ok(());
    }
    apply_gate_pattern(&bin.file, bin.len, version)
}

// Byte-pattern gate patch (fallback when structural search fails,
// and the only gate path for non-ELF Windows/macOS binaries).
fn apply_gate_pattern(file: &std::fs::File, len: u64, version: &str) -> Result<()> {
    let hits = find_all_in_range(file, 0, len, &GATE_ORIGINAL, 8 << 20);
    match hits.len() {
        1 => {
            let at = hits[0] + GATE_SITE;
            write_at_file(file, at as u64, &GATE_PATCHED)?;
            println!("gate patch applied to bin/discord-phoenix");
            Ok(())
        }
        0 => {
            // Already patched? The expected window with the patched bytes.
            let mut patched = GATE_ORIGINAL;
            patched[GATE_SITE..GATE_SITE + 3].copy_from_slice(&GATE_PATCHED);
            if find_all_in_range(file, 0, len, &patched, 8 << 20).len() == 1 {
                println!("gate patch already present");
                Ok(())
            } else {
                Err(format!(
                    "gate patch pattern not found in build {version}. Discord likely rebuilt this function; \
                     try another channel (--channel ptb/stable) or report the version."
                )
                .into())
            }
        }
        n => Err(format!("gate patch pattern matches {n} places in build {version}; ambiguous, refusing to patch").into()),
    }
}

struct Section {
    name: String,
    addr: u64,
    off: u64,
    size: u64,
    flags: u64,
}

fn read_exact_at(file: &std::fs::File, off: u64, buf: &mut [u8]) -> Option<()> {
    let mut done = 0usize;
    while done < buf.len() {
        #[cfg(unix)]
        let r = file.read_at(&mut buf[done..], off + done as u64);
        #[cfg(windows)]
        let r = {
            use std::os::windows::fs::FileExt as _;
            file.seek_read(&mut buf[done..], off + done as u64)
        };
        match r {
            Ok(0) => return None,
            Ok(n) => done += n,
            Err(_) => return None,
        }
    }
    Some(())
}

fn write_at_file(file: &std::fs::File, off: u64, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        file.write_all_at(bytes, off)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt as _;
        let mut done = 0usize;
        while done < bytes.len() {
            let n = file.seek_write(&bytes[done..], off + done as u64)?;
            if n == 0 {
                return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "seek_write wrote 0 bytes"));
            }
            done += n;
        }
        Ok(())
    }
}

// Streaming substring search over a file range (positions relative
// to `start`). Reads in `chunk`-sized blocks with a needle-overlap
// carry between blocks, so peak memory stays at chunk size instead
// of the whole range. memmem is non-overlapping; none of our
// needles can overlap themselves.
fn find_all_in_range(
    file: &std::fs::File,
    start: u64,
    size: u64,
    needle: &[u8],
    chunk: usize,
) -> Vec<usize> {
    if needle.is_empty() || size < needle.len() as u64 || chunk == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let carry_len = needle.len() - 1;
    let mut tail: Vec<u8> = Vec::new();
    let mut pos = start;
    let end = start + size;
    while pos < end {
        let want = std::cmp::min(chunk as u64, end - pos) as usize;
        let mut buf = Vec::with_capacity(tail.len() + want);
        buf.extend_from_slice(&tail);
        let base_len = buf.len();
        buf.resize(base_len + want, 0);
        if read_exact_at(file, pos, &mut buf[base_len..]).is_none() {
            break;
        }
        let buf_abs_start = pos - tail.len() as u64;
        for m in memchr::memmem::find_iter(&buf, needle) {
            let abs = buf_abs_start + m as u64;
            // Report matches that extend into this chunk (they were
            // not yet complete in the previous chunk's buffer);
            // matches ending at or before `pos` were already reported.
            if abs + needle.len() as u64 > pos {
                out.push((abs - start) as usize);
            }
        }
        if carry_len > 0 {
            let keep = std::cmp::min(carry_len, buf.len());
            tail = buf[buf.len() - keep..].to_vec();
        } else {
            tail.clear();
        }
        pos += want as u64;
    }
    out
}

// The target binary on disk, accessed in chunks. Finders never hold
// the whole ~450 MB file in RAM: scans stream in `chunk`-sized
// blocks and random lookups are small pread()s. Peak RSS during
// install is then dominated by the unpack phase, not the patching.
struct Bin {
    file: std::fs::File,
    secs: Vec<Section>,
    len: u64,
    chunk: usize,
}

impl Bin {
    fn open(file: std::fs::File) -> Option<Bin> {
        let len = file.metadata().ok()?.len();
        let mut hdr = [0u8; 64];
        read_exact_at(&file, 0, &mut hdr)?;
        if &hdr[0..4] != b"\x7fELF" || hdr[4] != 2 || hdr[5] != 1 {
            return None;
        }
        let u16_at = |at: usize| -> Option<u16> {
            Some(u16::from_le_bytes(hdr.get(at..at + 2)?.try_into().ok()?))
        };
        let u64_at = |at: usize| -> Option<u64> {
            Some(u64::from_le_bytes(hdr.get(at..at + 8)?.try_into().ok()?))
        };
        let shoff = u64_at(0x28)? as usize;
        let (entsize, shnum, shstrndx) =
            (u16_at(0x3A)? as usize, u16_at(0x3C)? as usize, u16_at(0x3E)? as usize);
        if entsize < 64 || shoff.checked_add(shnum.checked_mul(entsize)?)? > len as usize || shstrndx >= shnum {
            return None;
        }
        let mut shbytes = vec![0u8; shnum * entsize];
        read_exact_at(&file, shoff as u64, &mut shbytes)?;
        let mut raw = Vec::with_capacity(shnum);
        for n in 0..shnum {
            let o = n * entsize;
            let f = |rel: usize, l: usize| shbytes.get(o + rel..o + rel + l);
            let nameoff = u32::from_le_bytes(f(0, 4)?.try_into().ok()?);
            let flags = u64::from_le_bytes(f(8, 8)?.try_into().ok()?);
            let addr = u64::from_le_bytes(f(16, 8)?.try_into().ok()?);
            let off = u64::from_le_bytes(f(24, 8)?.try_into().ok()?);
            let size = u64::from_le_bytes(f(32, 8)?.try_into().ok()?);
            raw.push((nameoff, flags, addr, off, size));
        }
        let (_, _, _, shstr_off, shstr_size) = raw[shstrndx];
        if shstr_size > (1 << 20) {
            return None;
        }
        let mut shstr = vec![0u8; shstr_size as usize];
        read_exact_at(&file, shstr_off, &mut shstr)?;
        let secs = raw.into_iter().map(|(nameoff, flags, addr, off, size)| {
            let name = shstr.get(nameoff as usize..).map(|s| {
                let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
                String::from_utf8_lossy(&s[..end]).into_owned()
            }).unwrap_or_default();
            Section { name, addr, off, size, flags }
        }).collect();
        Some(Bin { file, secs, len, chunk: 8 << 20 })
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> Option<()> {
        read_exact_at(&self.file, off, buf)
    }

    fn read_range(&self, off: u64, len: usize) -> Option<Vec<u8>> {
        let mut v = vec![0u8; len];
        self.read_at(off, &mut v)?;
        Some(v)
    }

    fn read_va(&self, va: u64, n: usize) -> Option<Vec<u8>> {
        let o = va_to_off(&self.secs, va)?;
        self.read_range(o as u64, n)
    }

    fn i32_at_va(&self, va: u64) -> Option<i32> {
        let o = va_to_off(&self.secs, va)?;
        let mut b = [0u8; 4];
        self.read_at(o as u64, &mut b)?;
        Some(i32::from_le_bytes(b))
    }

    fn qword_at_va(&self, va: u64) -> Option<u64> {
        let o = va_to_off(&self.secs, va)?;
        let mut b = [0u8; 8];
        self.read_at(o as u64, &mut b)?;
        Some(u64::from_le_bytes(b))
    }

    fn va_starts_with(&self, va: u64, prefix: &[u8]) -> bool {
        self.read_va(va, prefix.len()).map(|v| v.as_slice() == prefix).unwrap_or(false)
    }

    fn write_at(&self, off: u64, bytes: &[u8]) -> std::io::Result<()> {
        write_at_file(&self.file, off, bytes)
    }

    fn find_all_in_range(&self, start: u64, size: u64, needle: &[u8]) -> Vec<usize> {
        find_all_in_range(&self.file, start, size, needle, self.chunk)
    }

    // Streaming scan_rela(task): visit (r_offset, r_info, r_addend)
    // for each 24-byte RELA record; closure returns false to stop.
    fn scan_rela(&self, rela: &Section, f: &mut dyn FnMut(u64, u64, i64) -> bool) {
        let chunk = (self.chunk / 24).max(1) * 24;
        let mut pos = rela.off;
        let end = rela.off + rela.size;
        while pos < end {
            let want = std::cmp::min(chunk as u64, end - pos) as usize;
            let Some(buf) = self.read_range(pos, want) else { return };
            for e in buf.chunks_exact(24) {
                let r_off = u64::from_le_bytes(e[0..8].try_into().unwrap());
                let r_info = u64::from_le_bytes(e[8..16].try_into().unwrap());
                let r_add = i64::from_le_bytes(e[16..24].try_into().unwrap());
                if !f(r_off, r_info, r_add) {
                    return;
                }
            }
            pos += want as u64;
        }
    }

    fn rela_addend_at(&self, rela: &Section, want_off: u64) -> Option<u64> {
        let mut found = None;
        self.scan_rela(rela, &mut |o, info, add| {
            if info & 0xFFFF_FFFF == 8 && o == want_off && add >= 0 {
                found = Some(add as u64);
                false
            } else {
                true
            }
        });
        found
    }
}

fn section_by_name<'a>(secs: &'a [Section], name: &str) -> Option<&'a Section> {
    secs.iter().find(|s| s.name == name)
}

fn va_to_off(secs: &[Section], va: u64) -> Option<usize> {
    secs.iter()
        .filter(|s| s.flags & 2 != 0)
        .find(|s| va >= s.addr && va < s.addr + s.size)
        .map(|s| (s.off + (va - s.addr)) as usize)
}

// (i32/byte VA reads now live on Bin: i32_at_va/qword_at_va/va_starts_with.)

// Function boundaries from .eh_frame_hdr: a sorted table of FDE start
// addresses (datarel i32 offsets from the section address). The
// function containing an address runs to the next FDE start.
struct EhHdr {
    addr: u64,
    table_off: usize,
    count: usize,
}

impl EhHdr {
    fn new(bin: &Bin) -> Option<Self> {
        let s = section_by_name(&bin.secs, ".eh_frame_hdr")?;
        let off = s.off as usize;
        let mut hdr = [0u8; 12];
        bin.read_at(s.off, &mut hdr)?;
        if hdr[0] != 1 || hdr[2] != 0x03 || hdr[3] != 0x3B {
            return None; // not udata4 count + datarel/sdata4 table
        }
        let count = u32::from_le_bytes(hdr[8..12].try_into().ok()?) as usize;
        Some(Self { addr: s.addr, table_off: off + 12, count })
    }

    fn init_at(&self, bin: &Bin, idx: usize) -> Option<u64> {
        let mut b = [0u8; 4];
        bin.read_at((self.table_off + idx * 8) as u64, &mut b)?;
        let raw = i32::from_le_bytes(b);
        Some(self.addr.wrapping_add(raw as i64 as u64))
    }

    fn find(&self, bin: &Bin, va: u64) -> Option<(u64, u64)> {
        let (mut lo, mut hi) = (0usize, self.count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.init_at(bin, mid)? <= va { lo = mid + 1; } else { hi = mid; }
        }
        if lo == 0 { return None; }
        let start = self.init_at(bin, lo - 1)?;
        let end = if lo < self.count { self.init_at(bin, lo)? } else { start + 0x100000 };
        Some((start, end))
    }
}

impl Bin {
    // RIP-relative LEA/MOV references in .text to any address in
    // `targets`, streaming .text in chunks (one SIMD pass over REX
    // bytes per chunk, with a 7-byte overlap into the next chunk so
    // instructions crossing chunk boundaries are still decoded).
    fn lea_refs(&self, text: &Section, targets: &HashSet<u64>) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let mut base = text.off;
        let end = text.off + text.size;
        while base < end {
            let want = std::cmp::min(self.chunk as u64, end - base) as usize;
            let ext = std::cmp::min(want + 7, (self.len - base) as usize);
            let Some(code) = self.read_range(base, ext) else { break };
            for i in memchr::memchr2_iter(0x48, 0x4C, &code) {
                if i >= want || i + 7 > code.len() {
                    break;
                }
                let opcode = code[i + 1];
                if (opcode != 0x8D && opcode != 0x8B) || code[i + 2] & 0xC7 != 5 {
                    continue;
                }
                let pc = text.addr + (base - text.off) + i as u64;
                let disp = i32::from_le_bytes(code[i + 3..i + 7].try_into().unwrap()) as i64;
                let Some(target) = pc.checked_add_signed(7 + disp) else { continue };
                if targets.contains(&target) {
                    out.push((pc, target));
                }
            }
            base += want as u64;
        }
        out
    }

    // Aligned pointer-sized words in [off, off+size) whose value is in
    // `targets`, returned as the virtual addresses of those slots.
    fn pointers_to_in_range(&self, addr: u64, off: u64, size: u64, targets: &HashSet<u64>) -> Vec<u64> {
        let mut out = Vec::new();
        let mut base = off;
        let end = off + size;
        let w = std::mem::size_of::<u64>() as u64;
        while base < end {
            let want = std::cmp::min(self.chunk as u64, end - base) as usize;
            let Some(buf) = self.read_range(base, want) else { break };
            let mut i = ((w - (base - off) % w) % w) as usize;
            while i + 8 <= buf.len() {
                let v = u64::from_le_bytes(buf[i..i + 8].try_into().unwrap());
                if targets.contains(&v) {
                    out.push(addr + (base - off) + i as u64);
                }
                i += 8;
            }
            base += want as u64;
        }
        out
    }

    // Direct call (E8 rel32) sites in .text whose target is in `targets`.
    // Immediates can look like a call opcode, so results are candidates.
    fn call_refs(&self, text: &Section, targets: &HashSet<u64>) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let mut base = text.off;
        let end = text.off + text.size;
        while base < end {
            let want = std::cmp::min(self.chunk as u64, end - base) as usize;
            let ext = std::cmp::min(want + 5, (self.len - base) as usize);
            let Some(code) = self.read_range(base, ext) else { break };
            for i in memchr::memchr_iter(0xE8, &code) {
                if i >= want || i + 5 > code.len() {
                    break;
                }
                let pc = text.addr + (base - text.off) + i as u64;
                let rel = i32::from_le_bytes(code[i + 1..i + 5].try_into().unwrap()) as i64;
                if let Some(target) = pc.checked_add_signed(5 + rel) {
                    if targets.contains(&target) {
                        out.push((pc, target));
                    }
                }
            }
            base += want as u64;
        }
        out
    }

    // `call qword ptr [rip+disp32]` (FF 15) sites whose GOT slot is a
    // RELATIVE relocation to a target function. Cross-crate Rust calls
    // often go through such slots, so direct E8 scanning misses them.
    fn indirect_call_refs(&self, text: &Section, relocs: &std::collections::HashMap<u64, u64>, targets: &HashSet<u64>) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let mut base = text.off;
        let end = text.off + text.size;
        while base < end {
            let want = std::cmp::min(self.chunk as u64, end - base) as usize;
            let ext = std::cmp::min(want + 6, (self.len - base) as usize);
            let Some(code) = self.read_range(base, ext) else { break };
            for i in memchr::memchr_iter(0xFF, &code) {
                if i >= want || i + 6 > code.len() {
                    break;
                }
                if code[i + 1] != 0x15 {
                    continue;
                }
                let pc = text.addr + (base - text.off) + i as u64;
                let disp = i32::from_le_bytes(code[i + 2..i + 6].try_into().unwrap()) as i64;
                let Some(slot) = pc.checked_add_signed(6 + disp) else { continue };
                if let Some(target) = relocs.get(&slot) {
                    if targets.contains(target) {
                        out.push((pc, *target));
                    }
                }
            }
            base += want as u64;
        }
        out
    }

    fn read_jump_table(&self, pc: u64) -> Option<u64> {
        let off = va_to_off(&self.secs, pc)?;
        let mut b = [0u8; 20];
        self.read_at(off as u64, &mut b)?;
        decode_jump_table(&b, pc)
    }
}

// Decode `lea tab,[rip+disp]; movslq tgt,[tab+idx*4]; add tgt,tab; jmp tgt`
// at `pc` (port of Vendicated's readX64JumpTable). `b` holds the 20
// bytes starting at `pc`. Returns the table address in .rodata.
fn decode_jump_table(b: &[u8], pc: u64) -> Option<u64> {
    if b.len() < 20 {
        return None;
    }
    if b[0] & 0xFB != 0x48 || b[1] != 0x8D {
        return None;
    }
    let lea = b[2];
    let table = ((b[0] & 4) << 1) | ((lea >> 3) & 7);
    let (rex, operand, sib) = (b[7], b[9], b[10]);
    let target = ((rex & 4) << 1) | ((operand >> 3) & 7);
    let index = ((rex & 2) << 2) | ((sib >> 3) & 7);
    let move_rex = 0x48 | ((target >> 3) << 2) | ((index >> 3) << 1) | (table >> 3);
    let move_operand = 4 | ((target & 7) << 3);
    let move_sib = 0x80 | ((index & 7) << 3) | (table & 7);
    if lea & 0xC7 != 5 || b[7] != move_rex || b[8] != 0x63 || b[9] != move_operand || b[10] != move_sib
        || (table & 7) == 5 || table == 4 || index == 4 || target == 4
        || table == index || target == table
    {
        return None;
    }
    let add = 11;
    let opcode = b[add + 1];
    if opcode != 0x01 && opcode != 0x03 {
        return None;
    }
    let (reg, rm) = if opcode == 0x01 { (table, target) } else { (target, table) };
    let add_rex = 0x48 | ((reg >> 3) << 2) | (rm >> 3);
    let add_operand = 0xC0 | ((reg & 7) << 3) | (rm & 7);
    let jump: &[u8] = if target < 8 { &[0xFF, 0xE0 | target] } else { &[0x41, 0xFF, 0xE0 | (target & 7)] };
    if b[add] != add_rex || b[add + 2] != add_operand || &b[add + 3..add + 3 + jump.len()] != jump {
        return None;
    }
    let disp = i32::from_le_bytes(b[3..7].try_into().ok()?) as i64;
    pc.checked_add_signed(7 + disp)
}

// Locate the panel-title jump table and the panel indices of the
// three restricted panels. Returns (table addr, [exp, build, dev]).
fn find_title_table(bin: &Bin) -> Option<(u64, [usize; 3])> {
    let secs = &bin.secs;
    let text = section_by_name(secs, ".text")?;
    let rodata = section_by_name(secs, ".rodata")?;
    let mut targets: HashSet<u64> = HashSet::new();
    let mut title_of: BTreeMap<u64, usize> = BTreeMap::new();
    for (ti, title) in PANEL_TITLES.iter().enumerate() {
        for pos in bin.find_all_in_range(rodata.off, rodata.size, title) {
            let va = rodata.addr + pos as u64;
            targets.insert(va);
            title_of.insert(va, ti);
        }
    }
    let eh = EhHdr::new(bin)?;
    let mut groups: BTreeMap<(u64, u64), Vec<(u64, usize)>> = BTreeMap::new();
    for (pc, t) in bin.lea_refs(text, &targets) {
        if let (Some(ti), Some(range)) = (title_of.get(&t), eh.find(bin, pc)) {
            groups.entry(range).or_default().push((pc, *ti));
        }
    }
    let mut found: Vec<((u64, u64), Vec<(u64, usize)>)> = groups.into_iter()
        .filter(|(_, refs)| refs.iter().map(|r| r.1).collect::<HashSet<_>>() == HashSet::from([0, 1, 2]))
        .collect();
    if found.len() != 1 {
        return None;
    }
    let ((fn_start, fn_end), trefs) = found.pop()?;
    let first_ref = trefs.iter().map(|r| r.0).min()?;
    // Scan this function (before the first title reference) for the
    // jump-table dispatch that serves all three panels.
    let win_off = va_to_off(secs, fn_start)?;
    let win_end = va_to_off(secs, first_ref)?;
    if win_end - win_off > (16 << 20) {
        return None; // sanity bound; real title functions are a few KB here
    }
    let window = bin.read_range(win_off as u64, win_end - win_off)?;
    let mut result: Option<(u64, [usize; 3])> = None;
    for i in 1..window.len().saturating_sub(6) {
        if window[i] != 0x8D || (window[i - 1] != 0x48 && window[i - 1] != 0x4C) {
            continue;
        }
        let pc = fn_start + (i - 1) as u64;
        let Some(table) = bin.read_jump_table(pc) else { continue };
        let mut entries = Vec::new();
        for idx in 0..256 {
            let Some(d) = bin.i32_at_va(table + idx * 4) else { break };
            let Some(e) = table.checked_add_signed(d as i64) else { break };
            if !(fn_start..fn_end).contains(&e) { break; }
            entries.push(e);
        }
        if entries.len() < 10 {
            continue;
        }
        let sorted: BTreeSet<u64> = entries.iter().copied().collect();
        let mut panels: [Option<usize>; 3] = [None, None, None];
        let mut ok = true;
        for (rpc, ti) in &trefs {
            let Some(tgt) = sorted.iter().rev().find(|&&e| e <= *rpc && *rpc < e + 0x140) else { ok = false; break };
            let Some(idx) = entries.iter().position(|&e| e == *tgt) else { ok = false; break };
            match panels[*ti] {
                Some(prev) if prev != idx => { ok = false; break; }
                _ => panels[*ti] = Some(idx),
            }
        }
        let panels = match panels { [Some(a), Some(b), Some(c)] => [a, b, c], _ => continue };
        if !ok || panels.iter().collect::<HashSet<_>>().len() != 3 {
            continue;
        }
        if result.is_some() {
            return None; // ambiguous
        }
        result = Some((table, panels));
    }
    result
}

// Find the visibility entries of the Experiments, Build Overrides and
// Developer Options panels to overwrite. Returns (entry file offset,
// replacement entry bytes) per entry. All three share one restricted
// stub target, so a single return-true entry serves all of them.
fn find_experiments_entries(bin: &Bin) -> Vec<(usize, [u8; 4])> {
    let secs = &bin.secs;
    let Some(text) = section_by_name(secs, ".text") else { return Vec::new() };
    let Some((title_table, panels)) = find_title_table(bin) else { return Vec::new() };
    if panels.iter().max().copied().unwrap_or(usize::MAX) >= 64 {
        return Vec::new(); // visibility tables we read hold 64 entries
    }
    let nearby: HashSet<u64> = (20..256u64).map(|k| title_table + k * 4).collect();
    let mut candidates: Vec<Vec<(usize, [u8; 4])>> = Vec::new();
    let mut already: Vec<Vec<(usize, [u8; 4])>> = Vec::new();
    for (pc, taddr) in bin.lea_refs(text, &nearby) {
        let Some(table) = bin.read_jump_table(pc) else { continue };
        if table != taddr {
            continue;
        }
        let Some(table_off) = va_to_off(secs, table) else { continue };
        let entries: Vec<u64> = (0..64).map(|k| {
            bin.i32_at_va(table + k * 4)
                .and_then(|d| table.checked_add_signed(d as i64))
                .unwrap_or(u64::MAX)
        }).collect();
        let Some(src_idx) = entries.iter().position(|&e| bin.va_starts_with(e, &RET_TRUE)) else { continue };
        if entries.iter().filter(|&&e| bin.va_starts_with(e, &RET_TRUE)).count() < 3 {
            continue;
        }
        let Some(src) = bin.read_va(table + (src_idx * 4) as u64, 4).and_then(|v| v.try_into().ok()) else { continue };
        let Some(first_max) = panels.iter().min().copied() else { continue };
        for first in 0..=first_max {
            let (ie, ib, id) = (panels[0] - first, panels[1] - first, panels[2] - first);
            let (te, tb, td) = (entries[ie], entries[ib], entries[id]);
            let near = entries[..=ie.max(ib).max(id)]
                .iter().filter(|&&e| e.abs_diff(pc) <= 0x400).count();
            if near < 10 {
                continue;
            }
            if te == tb && tb == td && is_restricted_stub(bin.read_va(te, 4).as_deref())
                && te.abs_diff(pc) <= 0x400
            {
                candidates.push(vec![
                    (table_off + ie * 4, src),
                    (table_off + ib * 4, src),
                    (table_off + id * 4, src),
                ]);
            } else if bin.va_starts_with(te, &RET_TRUE)
                && tb == td && is_restricted_stub(bin.read_va(tb, 4).as_deref())
            {
                // Possibly already patched (Experiments unlocked by an
                // older Cat-Cord, the other two still restricted). A
                // shifted window on a stock binary matches this too, so
                // only honour it when no real candidate exists.
                let Some(cur) = bin.read_va(table + (ie * 4) as u64, 4).and_then(|v| v.try_into().ok()) else { continue };
                already.push(vec![
                    (table_off + ie * 4, cur),
                    (table_off + ib * 4, src),
                    (table_off + id * 4, src),
                ]);
            }
        }
    }
    if candidates.len() == 1 {
        candidates.pop().unwrap_or_default()
    } else if candidates.is_empty() && already.len() == 1 {
        already.pop().unwrap_or_default()
    } else {
        Vec::new()
    }
}

fn apply_experiments_patch_data(bin: &Bin) {
    let entries = find_experiments_entries(bin);
    if entries.is_empty() {
        println!(
            "warning: experiments patch pattern not found in this build; skipping it (gate patch still applied). \
             Use --no-experiments to silence this, or report the build version."
        );
        return;
    }
    let mut changed = 0usize;
    for (off, bytes) in entries {
        if bin.read_range(off as u64, bytes.len()).as_deref() == Some(&bytes[..]) {
            continue;
        }
        if let Err(e) = bin.write_at(off as u64, &bytes) {
            println!("warning: could not write experiments patch: {e}; skipping it");
            return;
        }
        changed += 1;
    }
    if changed == 0 {
        println!("experiments patch already present in bin/discord-phoenix");
    } else {
        println!("experiments patch applied to bin/discord-phoenix (Experiments, Build Overrides and Developer Options unlocked)");
    }
}

// Expand a "sentry.io" occurrence in `s` to its full host span.
fn sentry_host_span(s: &[u8], at: usize) -> Option<(usize, usize)> {
    let is_host = |c: u8| c.is_ascii_alphanumeric() || c == b'.' || c == b'-';
    let mut start = at;
    while start > 0 && is_host(s[start - 1]) {
        start -= 1;
    }
    let mut end = at + "sentry.io".len();
    while end < s.len() && is_host(s[end]) {
        end += 1;
    }
    let span = &s[start..end];
    if !(10..=64).contains(&span.len())
        || start == 0 || s[start - 1] != b'@'
        || s.get(end) != Some(&b'/')
        || !span.windows(8).any(|w| w == b".ingest.")
    {
        return None;
    }
    Some((start, end - start))
}

fn apply_telemetry_patch_data(bin: &Bin) {
    let Some(rodata) = section_by_name(&bin.secs, ".rodata") else {
        println!("warning: no .rodata section; skipping telemetry block");
        return;
    };
    let ro_off = rodata.off as usize;
    let ro_addr = rodata.addr;
    let ro_size = rodata.size;
    // Collect (rodata offset, len, label) spans on the original
    // bytes first, then apply — overlapping spans are skipped.
    let mut spans: Vec<(usize, usize, &'static str)> = Vec::new();
    let mut skipped: Vec<&str> = Vec::new();
    // Sentry ingest host (expanded from the sentry.io occurrence).
    // Read a small window around the occurrence to expand the span.
    let sentry_hits = bin.find_all_in_range(rodata.off, rodata.size, b"sentry.io");
    match sentry_hits.len() {
        1 => {
            let occ = sentry_hits[0];
            let win_start = occ.saturating_sub(64);
            let win_len = std::cmp::min(ro_size as usize - win_start, 160);
            let span = bin.read_range(rodata.off + win_start as u64, win_len)
                .and_then(|w| sentry_host_span(&w, occ - win_start).map(|(s, l)| (win_start + s, l)));
            match span {
                Some((start, len)) => spans.push((start, len, "sentry ingest host")),
                None => {
                    skipped.push("sentry ingest host");
                    println!("warning: telemetry target 'sentry ingest host' failed DSN shape check; skipping it");
                }
            }
        }
        n => {
            skipped.push("sentry ingest host");
            println!("warning: telemetry target 'sentry ingest host' found {n} time(s) (expected exactly 1); skipping it");
        }
    }
    let mut push_exact = |needle: &[u8], label: &'static str, filter: &dyn Fn(usize) -> bool| {
        let hits: Vec<usize> = bin.find_all_in_range(rodata.off, rodata.size, needle)
            .into_iter().filter(|&p| filter(p)).collect();
        if hits.len() == 1 {
            spans.push((hits[0], needle.len(), label));
        } else {
            skipped.push(label);
            println!("warning: telemetry target '{label}' found {} time(s) (expected exactly 1); skipping it", hits.len());
        }
    };
    push_exact(b"dc-telemetry.net", "dc-telemetry.net", &|_| true);
    push_exact(b"datadog.discord.tools", "datadog.discord.tools", &|_| true);
    // "/science" route, excluding the "routes/science.rs" file path.
    push_exact(b"/science", "/science route", &|p| {
        bin.read_va(ro_addr + (p + 8) as u64, 1).map(|v| v[0]) != Some(b'.')
    });
    // Env names. SENTRY_DSN also occurs inside HOOK_SENTRY_DSN
    // (preceded by '_'); the standalone name is the one to blank.
    push_exact(b"HOOK_SENTRY_DSN", "HOOK_SENTRY_DSN env name", &|_| true);
    push_exact(b"SENTRY_DSN", "SENTRY_DSN env name", &|p| {
        p == 0 || bin.read_va(ro_addr + (p - 1) as u64, 1).map(|v| v[0]) != Some(b'_')
    });
    push_exact(b"CRASH_REPORTS", "CRASH_REPORTS env name", &|_| true);

    spans.sort();
    let mut blocked = 0usize;
    let mut last_end = 0usize;
    for (start, len, label) in spans {
        if start < last_end {
            skipped.push(label);
            println!("warning: telemetry target '{label}' overlaps another target; skipping it");
            continue;
        }
        match bin.write_at((ro_off + start) as u64, &vec![0u8; len]) {
            Ok(()) => {
                println!("telemetry block: {label} neutralized");
                blocked += 1;
                last_end = start + len;
            }
            Err(e) => {
                skipped.push(label);
                println!("warning: could not neutralize telemetry target '{label}': {e}");
                last_end = start + len;
            }
        }
    }
    if skipped.is_empty() {
        println!("telemetry patch applied ({blocked} targets blocked)");
    } else {
        println!(
            "warning: telemetry NOT fully blocked (skipped: {}); {} target(s) blocked",
            skipped.join(", "),
            blocked
        );
    }
}

// Built-in updater block (part of the update check above): blank
// Phoenix's signed-manifest feed host in .rodata so its splash
// updater fails closed instead of downloading a stock build over
// this install. Same-length overwrite, exactly one hit required.
fn apply_updater_block_data(bin: &Bin) {
    let Some(rodata) = section_by_name(&bin.secs, ".rodata") else {
        println!("warning: no .rodata section; built-in updater left alone");
        return;
    };
    let hits = bin.find_all_in_range(rodata.off, rodata.size, b"updates.discord.com");
    match hits.len() {
        1 => {
            match bin.write_at(rodata.off + hits[0] as u64, &vec![0u8; b"updates.discord.com".len()]) {
                Ok(()) => println!("updater block: updates.discord.com neutralized (Cat-Cord handles updates)"),
                Err(e) => println!("warning: could not neutralize updater host: {e}"),
            }
        }
        0 => println!("warning: updater host not found (already blocked?); built-in updater may still run"),
        n => println!("warning: updater host found {n} time(s) (expected exactly 1); built-in updater left alone"),
    }
}

// Move the real Phoenix binary aside and put the update-check
// launcher wrapper in its place. Returns the real binary's path.
fn install_launcher_wrapper(install_dir: &Path, exe_rel: &Path) -> Result<PathBuf> {
    let exe_path = install_dir.join(exe_rel);
    let real_path = exe_path.with_extension("catcord-real");
    if real_path.exists() {
        println!("warning: {} already exists; launcher wrapper skipped", real_path.display());
        return Ok(real_path);
    }
    fs::rename(&exe_path, &real_path)?;
    if let Err(e) = fs::write(&exe_path, LAUNCHER_WRAPPER) {
        // Best effort: put the real binary back so the install still launches.
        let _ = fs::rename(&real_path, &exe_path);
        return Err(format!("could not write launcher wrapper {}: {e}", exe_path.display()).into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&exe_path, fs::Permissions::from_mode(0o755));
    }
    println!("update check: launcher wrapper installed at {} (real binary: {})", exe_path.display(), real_path.display());
    Ok(real_path)
}

// Optional --perf-profile: seed conservative animation-reduction
// settings into Phoenix's device prefs (only when the file already
// exists - never create a half-initialized prefs file). Each pref is
// itself a JSON string inside the prefs object, so it is parsed,
// edited and re-serialized. Reversible in Discord's appearance
// settings.
// Runs `f` on the JSON object stored at `key` of device_prefs.json.
// Existing keys only; the file is left untouched when nothing changed.
fn with_pref_object(key: &str, f: &dyn Fn(&mut serde_json::Map<String, serde_json::Value>) -> usize) {
    let prefs_path = match home() {
        Ok(h) => h.join(".local/share/discord-phoenix/device_prefs.json"),
        Err(e) => {
            println!("prefs: no home dir ({e}); skipping");
            return;
        }
    };
    let text = match fs::read_to_string(&prefs_path) {
        Ok(t) => t,
        Err(e) => {
            println!("prefs: cannot read {} ({e}); run Discord once first, then reinstall", prefs_path.display());
            return;
        }
    };
    let mut prefs: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            println!("prefs: device prefs don't parse ({e}); skipping");
            return;
        }
    };
    let Some(obj) = prefs.as_object_mut() else {
        println!("prefs: device prefs is not a JSON object; skipping");
        return;
    };
    if seed_pref(obj, key, f) == 0 {
        println!("prefs: {key} already set (or key missing)");
        return;
    }
    match fs::write(&prefs_path, serde_json::to_string(&prefs).unwrap_or(text) + "\n") {
        Ok(()) => println!("prefs: {key} updated in {}", prefs_path.display()),
        Err(e) => println!("warning: could not write device prefs: {e}"),
    }
}

// Sets a top-level scalar pref, but only when the key already exists
// (never creates a half-initialized prefs file).
fn set_scalar_pref(key: &str, value: serde_json::Value) {
    set_scalar_pref_opts(key, value, false)
}

// `create` is only for prefs that are known to be booleans: the key is
// absent from device_prefs.json until the user touches that setting.
fn set_scalar_pref_opts(key: &str, value: serde_json::Value, create: bool) {
    let prefs_path = match home() {
        Ok(h) => h.join(".local/share/discord-phoenix/device_prefs.json"),
        Err(e) => {
            println!("prefs: no home dir ({e}); skipping");
            return;
        }
    };
    let text = match fs::read_to_string(&prefs_path) {
        Ok(t) => t,
        Err(e) => {
            println!("prefs: cannot read {} ({e}); run Discord once first, then reinstall", prefs_path.display());
            return;
        }
    };
    let mut prefs: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            println!("prefs: device prefs don't parse ({e}); skipping");
            return;
        }
    };
    let Some(obj) = prefs.as_object_mut() else {
        println!("prefs: device prefs is not a JSON object; skipping");
        return;
    };
    match obj.get(key) {
        None if !create => {
            println!("prefs: {key} not present; skipping");
            return;
        }
        None => {}
        Some(cur) if *cur == value => {
            println!("prefs: {key} already set");
            return;
        }
        Some(_) => {}
    }
    obj.insert(key.to_string(), value);
    match fs::write(&prefs_path, serde_json::to_string(&prefs).unwrap_or(text) + "\n") {
        Ok(()) => println!("prefs: {key} updated in {}", prefs_path.display()),
        Err(e) => println!("warning: could not write device prefs: {e}"),
    }
}

fn apply_named_pref_plugin(id: &str) {
    match id {
        // Equicord advancedPermissions: full permissions editor.
        "eq-advanced-permissions" => {
            set_scalar_pref("libdiscord.channel_permissions.advanced_mode", serde_json::json!("true"))
        }
        // Vencord alwaysAnimate: opposite of the perf profile.
        "vc-always-animate" => {
            with_pref_object("desktop.appearance", &|m| {
                if m.get("reduced_motion") == Some(&serde_json::json!(false)) {
                    0
                } else {
                    m.insert("reduced_motion".into(), false.into());
                    1
                }
            });
            with_pref_object("libdiscord.user_settings.motion_overrides", &|m| {
                let mut n = 0;
                for k in ["gif_auto_play", "animate_emoji", "animate_stickers"] {
                    if m.contains_key(k) && m.get(k) != Some(&serde_json::json!(true)) {
                        m.insert(k.into(), true.into());
                        n += 1;
                    }
                }
                n
            });
        }
        // Cat-Cord original: mute notification sounds, keep visuals.
        "no-notification-sounds" => {
            with_pref_object("desktop.notifications", &|m| {
                if m.get("disable_all_sounds") == Some(&serde_json::json!(true)) {
                    0
                } else {
                    m.insert("disable_all_sounds".into(), true.into());
                    1
                }
            });
        }
        // Cat-Cord original: disable the game overlay.
        "no-overlay" => {
            with_pref_object("desktop.overlay", &|m| {
                if m.get("enabled") == Some(&serde_json::json!(false)) {
                    0
                } else {
                    m.insert("enabled".into(), false.into());
                    1
                }
            });
        }
        // Cat-Cord original: start minimized / minimize to tray. The keys
        // are absent from device_prefs.json until the setting is touched,
        // so they are created as booleans (in-app effect unverified).
        "start-minimized" => {
            set_scalar_pref_opts("desktop.system.start_minimized", serde_json::json!(true), true)
        }
        "minimize-to-tray" => {
            set_scalar_pref_opts("desktop.system.minimize_to_tray", serde_json::json!(true), true)
        }
        // Equicord noNitroUpsell (and fakeNitro's client-side premium
        // half): the DevTools "Premium Type Override" pref. Phoenix
        // stores it as the string enum "tier_2" (verified by seeding
        // "2" and letting Phoenix normalize it).
        "eq-no-nitro-upsell" => {
            set_scalar_pref_opts("libdiscord.premium_type_override", serde_json::json!("tier_2"), true)
        }
        // Phoenix stores this scalar as the string "true" (verified by
        // seeding a boolean and reading back the normalized value).
        "developer-options" => {
            set_scalar_pref_opts("libdiscord.developer_options", serde_json::json!("true"), true)
        }
        // Vencord noSystemBadge: hide the taskbar/tray unread badge.
        "vc-no-system-badge" => {
            with_pref_object("desktop.notifications", &|m| {
                if m.get("unread_badge") == Some(&serde_json::json!(false)) {
                    0
                } else {
                    m.insert("unread_badge".into(), false.into());
                    1
                }
            });
        }
        // Equicord blockKrisp: stop using Krisp processing. The pref
        // equivalent turns both noise features off (the module itself
        // is not unloaded).
        "eq-block-krisp" => {
            with_pref_object("desktop.voice", &|m| {
                let mut n = 0;
                for k in ["noise_cancellation", "noise_suppression"] {
                    if m.contains_key(k) && m.get(k) != Some(&serde_json::json!(false)) {
                        m.insert(k.into(), false.into());
                        n += 1;
                    }
                }
                n
            });
        }
        // Vencord volumeBooster: raise the voice output volume past the
        // slider's 100% cap.
        "vc-volume-booster" => {
            set_scalar_pref("libdiscord.voice.output_volume", serde_json::json!(200))
        }
        // Cat-Cord original: don't duck other audio while streaming.
        "no-stream-attenuation" => {
            set_scalar_pref("libdiscord.voice.stream_attenuation", serde_json::json!(false))
        }
        // Cat-Cord original: keep the self stream preview when unfocused.
        "keep-stream-preview" => {
            with_pref_object("desktop.voice", &|m| {
                if m.get("pause_self_stream_preview_when_unfocused") == Some(&serde_json::json!(false)) {
                    0
                } else {
                    m.insert("pause_self_stream_preview_when_unfocused".into(), false.into());
                    1
                }
            });
        }
        // Vencord streamerModeOnStream: approximate by turning
        // Streamer Mode on with personal info and invites hidden.
        "vc-streamer-mode-on-stream" => {
            with_pref_object("desktop.appearance", &|m| {
                let Some(streamer) = m.get_mut("streamer").and_then(|v| v.as_object_mut()) else {
                    return 0;
                };
                let mut n = 0;
                for (k, v) in [("enabled", true), ("hide_personal_info", true), ("hide_invites", true)] {
                    if streamer.get(k) != Some(&serde_json::json!(v)) {
                        streamer.insert(k.into(), v.into());
                        n += 1;
                    }
                }
                n
            });
        }
        other => println!("warning: no pref implementation for plugin '{other}'"),
    }
}

fn apply_perf_profile() {
    let prefs_path = match home() {
        Ok(h) => h.join(".local/share/discord-phoenix/device_prefs.json"),
        Err(e) => {
            println!("perf profile: no home dir ({e}); skipping");
            return;
        }
    };
    if !prefs_path.exists() {
        println!(
            "perf profile: {} not found; run Discord once first, then reinstall with --perf-profile",
            prefs_path.display()
        );
        return;
    }
    let text = match fs::read_to_string(&prefs_path) {
        Ok(t) => t,
        Err(e) => {
            println!("perf profile: could not read device prefs: {e}; skipping");
            return;
        }
    };
    let mut prefs: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            println!("perf profile: device prefs don't parse ({e}); skipping");
            return;
        }
    };
    let Some(obj) = prefs.as_object_mut() else {
        println!("perf profile: device prefs is not a JSON object; skipping");
        return;
    };
    let mut changed = 0usize;
    changed += seed_pref(obj, "desktop.appearance", &|m| {
        if m.get("reduced_motion") == Some(&serde_json::json!(true)) {
            0
        } else {
            m.insert("reduced_motion".into(), true.into());
            1
        }
    });
    changed += seed_pref(obj, "libdiscord.user_settings.motion_overrides", &|m| {
        let mut n = 0;
        for k in ["gif_auto_play", "animate_emoji", "animate_stickers"] {
            if m.contains_key(k) && m.get(k) != Some(&serde_json::json!(false)) {
                m.insert(k.into(), false.into());
                n += 1;
            }
        }
        n
    });
    if changed == 0 {
        println!("perf profile: animation settings already reduced (or keys not present)");
        return;
    }
    match fs::write(&prefs_path, serde_json::to_string(&prefs).unwrap_or(text) + "\n") {
        Ok(()) => println!(
            "perf profile: reduced motion and animation overrides seeded in {}",
            prefs_path.display()
        ),
        Err(e) => println!("warning: perf profile could not write device prefs: {e}"),
    }
}

// Edit one JSON-in-a-string pref; returns how many keys changed.
fn seed_pref(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    f: &dyn Fn(&mut serde_json::Map<String, serde_json::Value>) -> usize,
) -> usize {
    let Some(s) = obj.get(key).and_then(|v| v.as_str()) else { return 0 };
    let mut inner: serde_json::Value = match serde_json::from_str(s) {
        Ok(v) => v,
        Err(_) => return 0,
    };
    let Some(m) = inner.as_object_mut() else { return 0 };
    let n = f(m);
    if n > 0 {
        obj.insert(key.to_string(), serde_json::Value::String(inner.to_string()));
    }
    n
}

// Remove the embedded Chromium module (discord_cef-* under
// lib/discord-phoenix/modules). Login is a native GPUI view and
// voice/video use the media engine, so the app runs without it;
// webview features (payments, apps/activities, captcha challenges,
// possibly Go Live) will not work. Opt-in only (--no-cef).
fn remove_cef_module(install_dir: &Path) {
    let modules = install_dir.join("lib/discord-phoenix/modules");
    let Ok(entries) = fs::read_dir(&modules) else {
        println!("cef: no modules dir at {}; nothing to remove", modules.display());
        return;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("discord_cef") {
            match fs::remove_dir_all(entry.path()) {
                Ok(()) => {
                    removed += 1;
                    println!("cef: removed {}", entry.path().display());
                }
                Err(e) => println!("warning: could not remove {}: {e}", entry.path().display()),
            }
        }
    }
    if removed == 0 {
        println!("cef: no discord_cef module found under {}", modules.display());
    }
}

fn make_executable(install_dir: &Path, exe_rel: &Path) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut rels: Vec<&str> = EXE_CANDIDATES.to_vec();
        rels.push("bin/discord-phoenix");
        for rel in rels {
            let p = install_dir.join(rel);
            if p.exists() {
                let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o755));
            }
        }
        let main_exe = install_dir.join(exe_rel);
        if main_exe.exists() {
            let _ = fs::set_permissions(&main_exe, fs::Permissions::from_mode(0o755));
        }
    }
    Ok(exe_rel.to_path_buf())
}

fn write_desktop_entry(install_dir: &Path, exe: &Path) -> Result<()> {
    if !cfg!(unix) {
        println!("desktop entry skipped on this platform");
        return Ok(());
    }
    let home = home()?;
    let icons = home.join(".local/share/icons");
    let apps = home.join(".local/share/applications");
    fs::create_dir_all(&icons)?;
    fs::create_dir_all(&apps)?;
    let icon_path = icons.join("catcord-phoenix.png");
    fs::write(&icon_path, ICON)?;
    let desktop = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Discord\n\
         Comment=Discord (patched by Cat-Cord)\n\
         Exec={} %U\n\
         Icon={}\n\
         Terminal=false\n\
         Categories=Network;InstantMessaging;\n\
         StartupWMClass=discord\n",
        install_dir.join(exe).display(),
        icon_path.display()
    );
    fs::write(apps.join("catcord-phoenix.desktop"), desktop)?;
    update_desktop_database(&apps);
    Ok(())
}

fn update_desktop_database(apps_dir: &Path) {
    let _ = Command::new("update-desktop-database").arg(apps_dir).status();
}

fn uninstall(install_dir: &Path) -> Result<()> {
    if install_dir.exists() {
        fs::remove_dir_all(install_dir)?;
        println!("removed {}", install_dir.display());
    }
    let home = home()?;
    let desktop = home.join(".local/share/applications/catcord-phoenix.desktop");
    if desktop.exists() {
        fs::remove_file(&desktop)?;
        println!("removed {}", desktop.display());
    }
    let icon = home.join(".local/share/icons/catcord-phoenix.png");
    if icon.exists() {
        let _ = fs::remove_file(&icon);
    }
    println!("done");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // lea rcx,[rip+0x100]; movslq rax,[rcx+rax*4]; add rax,rcx; jmp rax
    #[test]
    fn jump_table_decode() {
        let mut b = [0u8; 20];
        b[..16].copy_from_slice(&[
            0x48, 0x8D, 0x0D, 0x00, 0x01, 0x00, 0x00,
            0x48, 0x63, 0x04, 0x81, 0x48, 0x01, 0xC8, 0xFF, 0xE0,
        ]);
        let pc = 0x10100u64;
        assert_eq!(decode_jump_table(&b, pc), Some(pc + 7 + 0x100));
        // Zero bytes must not decode as a dispatch.
        assert_eq!(decode_jump_table(&[0u8; 20], pc), None);
    }

    #[test]
    fn sentry_host_span_expands_and_validates() {
        let s = b"https://key@o64374.ingest.us.sentry.io/4512rest";
        let at = s.windows(9).position(|w| w == b"sentry.io").unwrap();
        let (start, len) = sentry_host_span(s, at).unwrap();
        assert_eq!(&s[start..start + len], b"o64374.ingest.us.sentry.io");
        // No '@' before the host: not a DSN, must refuse.
        let s2 = b"https://example.com/sentry.io/1";
        let at2 = s2.windows(9).position(|w| w == b"sentry.io").unwrap();
        assert_eq!(sentry_host_span(s2, at2), None);
    }

    #[test]
    fn remove_cef_module_deletes_only_cef_dirs() {
        let root = std::env::temp_dir().join(format!("catcord-cef-test-{}", std::process::id()));
        let modules = root.join("lib/discord-phoenix/modules");
        let cef = modules.join("discord_cef-0");
        let other = modules.join("other_module");
        for d in [&cef, &other] {
            fs::create_dir_all(d).unwrap();
            fs::write(d.join("libcef.so"), b"x").unwrap();
        }
        remove_cef_module(&root);
        assert!(!cef.exists());
        assert!(other.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn launcher_wrapper_script_shape() {
        assert!(LAUNCHER_WRAPPER.starts_with("#!/bin/sh\n"));
        assert!(LAUNCHER_WRAPPER.contains("discord-phoenix.catcord-real"));
        assert!(LAUNCHER_WRAPPER.contains("CATCORD_SKIP_UPDATE_CHECK"));
        assert!(LAUNCHER_WRAPPER.contains(".catcord-install.json"));
        // Outdated launches are no longer blocked: Discord starts, the
        // update runs in the background after it exits, then a cheerful
        // restart prompt is shown.
        assert!(!LAUNCHER_WRAPPER.contains("exit 1\nfi\n\nexec"));
        assert!(LAUNCHER_WRAPPER.contains("spawn_bg_update"));
        assert!(LAUNCHER_WRAPPER.contains("Restart Discord"));
        assert!(LAUNCHER_WRAPPER.contains("flock -n 9"));
        // Plugin switches from the install receipt.
        assert!(LAUNCHER_WRAPPER.contains("plugin_background_updates"));
        assert!(LAUNCHER_WRAPPER.contains("plugin_self_update"));
        // Pref plugins enabled in the receipt survive background updates.
        assert!(LAUNCHER_WRAPPER.contains("pref_plugins"));
        assert!(LAUNCHER_WRAPPER.contains("--enable-plugin"));
        // The plugin-host runtime is preloaded when installed.
        assert!(LAUNCHER_WRAPPER.contains("libcatcord_runtime.so"));
        // Opt-in proxy wiring: --proxy-server plus a CA bundle.
        assert!(LAUNCHER_WRAPPER.contains("--proxy-server"));
        assert!(LAUNCHER_WRAPPER.contains("ca-bundle.pem"));
        assert!(LAUNCHER_WRAPPER.contains("runtime.env"));
        assert!(LAUNCHER_WRAPPER.contains("LD_PRELOAD"));
        // Silent Cat-Cord self-update from the latest GitHub release.
        assert!(LAUNCHER_WRAPPER.contains("api.github.com/repos/ExaBitX/Cat-Cord/releases/latest"));
        assert!(LAUNCHER_WRAPPER.contains("catcord/tooling"));
        assert!(LAUNCHER_WRAPPER.contains("catcord-patch"));
        assert!(LAUNCHER_WRAPPER.contains("catcord-installer"));
        assert!(LAUNCHER_WRAPPER.contains("${name}-linux-${uarch}"));
        assert!(LAUNCHER_WRAPPER.contains("catcord_self_update >/dev/null 2>&1 &"));
        assert!(LAUNCHER_WRAPPER.contains("flock -n 9"));
        // Heap fragmentation cap, only when the user hasn't set one.
        assert!(LAUNCHER_WRAPPER.contains("MALLOC_ARENA_MAX=2"));
        // Decoded-image cache cap (binary default is 64 MiB) and
        // aggressive heap trimming.
        assert!(LAUNCHER_WRAPPER.contains("GPUI_IMAGE_PAGE_BUDGET_MIB=32"));
        assert!(LAUNCHER_WRAPPER.contains("MALLOC_TRIM_THRESHOLD_=0"));
    }

    #[test]
    fn version_comparison_is_numeric() {
        assert!(version_lt_str("0.5.3", "0.5.4"));
        assert!(version_lt_str("0.5.4", "0.6.0"));
        assert!(version_lt_str("0.9", "0.10"));
        assert!(!version_lt_str("0.5.4", "0.5.4"));
        assert!(!version_lt_str("0.6.0", "0.5.4"));
    }

    #[test]
    fn runtime_plugin_table_is_consistent() {
        let mut ids: Vec<&str> = RUNTIME_PLUGINS.iter().map(|p| p.id).collect();
        let n = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), n, "runtime plugin ids must be unique");
        assert!(RUNTIME_PLUGINS.iter().all(|p| p.env.starts_with("CATCORD_RUNTIME_")));
        assert!(RUNTIME_PLUGINS.iter().any(|p| p.id == "block-keywords" && p.takes_value));
        assert!(RUNTIME_PLUGINS.iter().any(|p| p.id == "voice-log" && !p.takes_value));
    }

    #[test]
    fn plugin_management_alone_is_not_an_install() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(only_plugin_management(&a(&["--disable-plugin", "hello-hook"])));
        assert!(only_plugin_management(&a(&["--enable-plugin", "x", "--disable-plugin", "y"])));
        assert!(only_plugin_management(&a(&["--plugin-config", "/tmp/p.json"])));
        // These are install modifiers, never an install on their own.
        assert!(only_plugin_management(&a(&["--runtime-plugin", "voice-log"])));
        assert!(only_plugin_management(&a(&["--proxy-transform", "clear-urls"])));
        assert!(!only_plugin_management(&a(&[])));
        assert!(!only_plugin_management(&a(&["--channel", "canary", "--enable-plugin", "x"])));
        assert!(!only_plugin_management(&a(&["--uninstall"])));
        // A flag without its value is still plugin management: it
        // errors out instead of falling through to an install.
        assert!(only_plugin_management(&a(&["--enable-plugin"])));
    }

    #[test]
    fn install_launcher_wrapper_keeps_real_binary() {
        let root = std::env::temp_dir().join(format!("catcord-wrapper-test-{}", std::process::id()));
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("discord-phoenix"), b"real-binary").unwrap();
        let real = install_launcher_wrapper(&root, Path::new("bin/discord-phoenix")).unwrap();
        assert_eq!(fs::read(&real).unwrap(), b"real-binary");
        let wrapper = fs::read_to_string(bin.join("discord-phoenix")).unwrap();
        assert!(wrapper.starts_with("#!/bin/sh\n"));
        assert!(wrapper.contains("discord-phoenix.catcord-real"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(bin.join("discord-phoenix")).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn seed_pref_edits_json_string_values_only() {
        let mut obj = serde_json::Map::new();
        obj.insert("k".into(), serde_json::Value::String(r#"{"a":1,"b":true}"#.into()));
        obj.insert("plain".into(), serde_json::json!("not json"));
        obj.insert("num".into(), serde_json::json!(5));
        assert_eq!(
            seed_pref(&mut obj, "k", &|m| {
                m.insert("b".into(), false.into());
                1
            }),
            1
        );
        let v: serde_json::Value = serde_json::from_str(obj["k"].as_str().unwrap()).unwrap();
        assert_eq!(v, serde_json::json!({"a":1,"b":false}));
        // Non-JSON-string, non-object and missing values are left alone.
        assert_eq!(seed_pref(&mut obj, "plain", &|_| 1), 0);
        assert_eq!(seed_pref(&mut obj, "num", &|_| 1), 0);
        assert_eq!(seed_pref(&mut obj, "missing", &|_| 1), 0);
        assert_eq!(obj["plain"], serde_json::json!("not json"));
    }

    #[test]
    fn prune_distro_cache_keeps_only_current() {
        let root = std::env::temp_dir().join(format!("catcord-prune-test-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let keep = root.join("canary-2.0.101917.distro");
        for name in ["canary-2.0.101661.distro", "stable-2.0.101652.distro"] {
            fs::write(root.join(name), b"old").unwrap();
        }
        fs::write(&keep, b"new").unwrap();
        fs::write(root.join("notes.txt"), b"not a distro").unwrap();
        prune_distro_cache(&root, &keep);
        assert!(keep.exists());
        assert!(root.join("notes.txt").exists());
        let left: Vec<String> = fs::read_dir(&root).unwrap().flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left.len(), 2, "only the current distro and the non-distro file survive: {left:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn find_all_in_range_across_chunks() {
        let path = std::env::temp_dir().join(format!("catcord-findall-test-{}", std::process::id()));
        let content = b"xxneedlexxneedleneedle";
        fs::write(&path, content).unwrap();
        let file = fs::File::open(&path).unwrap();
        // Chunk size 4 < needle length: matches spanning chunk
        // boundaries (at 2 and 10) and starting on a boundary (16)
        // must all be found exactly once.
        assert_eq!(find_all_in_range(&file, 0, content.len() as u64, b"needle", 4), vec![2, 10, 16]);
        assert!(find_all_in_range(&file, 0, content.len() as u64, b"", 4).is_empty());
        assert!(find_all_in_range(&file, 0, 3, b"needle", 4).is_empty());
        let _ = fs::remove_file(&path);
    }
}
