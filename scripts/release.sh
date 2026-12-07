#!/usr/bin/env bash
# Bump lio-core, lio-uring, lio-backends, and lio, commit, tag, and push.
# BUMP is patch, minor, or major. The workflow runs `mise run test` first.
# This task does not publish. `mise run publish` does that, with the tokens.

set -euo pipefail

bump="${BUMP:?Set BUMP to patch, minor, or major}"
case "${bump}" in
  patch | minor | major) ;;
  *)
    echo "BUMP must be patch, minor, or major." >&2
    exit 1
    ;;
esac

cargo install cargo-edit --locked

git config user.name "github-actions[bot]"
git config user.email "github-actions[bot]@users.noreply.github.com"

old_core="$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "lio-core") | .version')"
old_uring="$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "lio-uring") | .version')"
old_backends="$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "lio-backends") | .version')"

cargo set-version -p lio-core --bump "${bump}"
cargo set-version -p lio-uring --bump "${bump}"
cargo set-version -p lio-backends --bump "${bump}"
cargo set-version -p lio --bump "${bump}"

core_version="$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "lio-core") | .version')"
uring_version="$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "lio-uring") | .version')"
backends_version="$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "lio-backends") | .version')"
version="$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[] | select(.name == "lio") | .version')"

sed -e "/^lio-core = /s/version = \"${old_core}\"/version = \"${core_version}\"/" \
    -e "/^lio-uring = /s/version = \"${old_uring}\"/version = \"${uring_version}\"/" \
    lio-backends/Cargo.toml > tmp && mv tmp lio-backends/Cargo.toml

sed -e "/^lio-core = /s/version = \"${old_core}\"/version = \"${core_version}\"/" \
    -e "/^lio-backends = /s/version = \"${old_backends}\"/version = \"${backends_version}\"/" \
    lio/Cargo.toml > tmp && mv tmp lio/Cargo.toml

git add lio/Cargo.toml lio-backends/Cargo.toml lio-core/Cargo.toml lio-uring/Cargo.toml Cargo.lock
git commit -m "release: v${version}"
git tag "v${version}"
git push origin main
git push origin "v${version}"
