#!/usr/bin/env bash
set -euo pipefail

image=${1:?Pass the candidate DMG path}
export LC_ALL=C

# DiskImages can briefly hold the newly created image open. Wait for a
# metadata read before starting the one checksum verification of this image.
for attempt in 1 2 3 4 5; do
  if output=$(hdiutil imageinfo "$image" -format </dev/null 2>&1); then
    exec hdiutil verify "$image" </dev/null
  else
    status=$?
  fi
  printf '%s\n' "$output" >&2
  case "$output" in
    *'hdiutil: imageinfo failed - Resource temporarily unavailable'*|*'hdiutil: imageinfo failed - Resource busy'*)
      if ((attempt == 5)); then exit "$status"; fi
      sleep 2
      ;;
    *) exit "$status" ;;
  esac
done
