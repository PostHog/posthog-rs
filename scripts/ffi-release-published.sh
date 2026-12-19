#!/usr/bin/env bash
# Prints true if the posthog-rs-ffi-v<version> GitHub Release is published, false if
# it's missing or a draft. Fails on any other lookup error, so an outage isn't
# mistaken for an unpublished release. Needs GH_TOKEN and GH_REPO.
set -euo pipefail

version=$1
if out=$(gh release view "posthog-rs-ffi-v$version" --json isDraft --jq '.isDraft == false' 2>&1); then
  echo "$out"
elif [ "$out" = "release not found" ]; then
  echo false
else
  echo "::error::Couldn't look up the posthog-rs-ffi-v$version release: $out" >&2
  exit 1
fi
