#!/bin/sh
# Publishes a tagged build as a GitHub release: downloads the artifacts of
# every workflow run for TAG, renames them to the release asset names and
# creates the release.
#
#   scripts/publish-release.sh v0.5.7 ["release notes"]
#
# Needs gh authenticated for the repository.
set -eu

TAG=${1:?usage: scripts/publish-release.sh TAG [NOTES]}
NOTES=${2:-"Cat-Cord $TAG"}
REPO=${CATCORD_REPO:-ExaBitX/Cat-Cord}

if gh release view "$TAG" --repo "$REPO" >/dev/null 2>&1; then
  echo "release $TAG already exists" >&2
  exit 1
fi

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

ids=$(gh run list --repo "$REPO" --limit 40 \
  --json databaseId,headBranch \
  --jq ".[] | select(.headBranch==\"$TAG\") | .databaseId")
if [ -z "$ids" ]; then
  echo "no workflow runs found for $TAG" >&2
  exit 1
fi
for id in $ids; do
  echo "downloading artifacts of run $id"
  gh run download "$id" --repo "$REPO" -D "$WORK" || true
done

ASSETS=$WORK/assets
mkdir -p "$ASSETS"
find "$WORK" -type f ! -path "$ASSETS/*" | while read -r f; do
  base=$(basename "$f")
  dir=$(basename "$(dirname "$f")")
  case "$base" in
    # Standalone binaries are named after their artifact.
    catcord-patch | catcord-installer) cp "$f" "$ASSETS/$dir" ;;
    catcord-patch.exe | catcord-installer.exe) cp "$f" "$ASSETS/$dir.exe" ;;
    # Packages keep their own names.
    *.deb | *.rpm | *.pkg.tar.zst | *.dmg | *.pkg) cp "$f" "$ASSETS/" ;;
  esac
done

count=$(find "$ASSETS" -type f | wc -l)
if [ "$count" -eq 0 ]; then
  echo "no publishable assets for $TAG" >&2
  exit 1
fi
ls -lh "$ASSETS"

gh release create "$TAG" --repo "$REPO" --title "$TAG" --notes "$NOTES" "$ASSETS"/*
