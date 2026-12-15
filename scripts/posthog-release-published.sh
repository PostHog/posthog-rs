#!/usr/bin/env bash
# Prints true if posthog <version> is fully released: posthog and posthog-rs on
# crates.io and a published GitHub Release. Prints false otherwise. Fails on any
# lookup error, so an outage isn't mistaken for an unpublished release. Needs
# GH_TOKEN and GH_REPO.
set -euo pipefail

version=$1
# The two crates publish one after the other, so check both.
for crate in posthog posthog-rs; do
  status=$(curl -s -o /dev/null -w '%{http_code}' -A "posthog-rs-release (github.com/PostHog/posthog-rs)" \
    "https://crates.io/api/v1/crates/$crate/$version")
  if [ "$status" = 404 ]; then
    echo false
    exit 0
  elif [ "$status" != 200 ]; then
    echo "::error::Couldn't check whether $crate $version is on crates.io (HTTP $status)" >&2
    exit 1
  fi
done
# The crates can be published while their GitHub Release failed or is a draft.
# Releases up to 1.3.0 used the bare version as their tag.
for tag in "posthog-v$version" "$version"; do
  if out=$(gh release view "$tag" --json isDraft --jq '.isDraft == false' 2>&1); then
    echo "$out"
    exit 0
  elif [ "$out" != "release not found" ]; then
    echo "::error::Couldn't look up the $tag release: $out" >&2
    exit 1
  fi
done
echo false
