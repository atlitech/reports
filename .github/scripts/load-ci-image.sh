#!/usr/bin/env bash
# kind is ready. Wait for the AMD64 build to publish its smoke-tested image in this run.
set -euo pipefail
work="${1:?temporary directory required}"
actions="repos/$GITHUB_REPOSITORY/actions"
run="$actions/runs/$GITHUB_RUN_ID"
while true; do
  artifact="$(gh api "$run/artifacts?name=rust-image-amd64" --jq \
    '.artifacts[] | select(.expired == false) | [.id, .digest] | @tsv')"
  if [[ -n "$artifact" ]]; then break; fi

  # Stop promptly if the producer failed. Its name includes the caller on pull requests.
  if gh api "$run/jobs?per_page=100" --jq '.jobs[] | select(.status == "completed" and .conclusion != "success") | .name' |
      grep -Eq '(^| / )image-amd64$'; then
    echo "::error::AMD64 image build failed"
    exit 1
  fi
  if (( SECONDS >= 1800 )); then
    echo "::error::Timed out waiting for the AMD64 image"
    exit 1
  fi
  sleep 5
done

read -r id digest <<< "$artifact"
[[ "$id" =~ ^[0-9]+$ && "$digest" =~ ^sha256:[0-9a-f]{64}$ ]]
gh api "$actions/artifacts/$id/zip" > "$work/image.zip"
actual="$(sha256sum "$work/image.zip")"
if [[ "sha256:${actual%% *}" != "$digest" ]]; then
  echo "::error::AMD64 artifact digest mismatch"
  exit 1
fi
unzip -p "$work/image.zip" image.tar.zst | zstd -dc | docker load
