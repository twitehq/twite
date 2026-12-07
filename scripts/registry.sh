#!/usr/bin/env bash
# Lists the publishable workspace crates by their state on crates.io, read from
# the sparse index, one crate name per line.
#
#   scripts/registry.sh published    crates with any version on crates.io
#   scripts/registry.sh unpublished  crates whose current version is not there
#
# The release workflow uses `published` to pick the crates `cargo
# semver-checks` has a baseline for, and `unpublished` so a rerun after a
# partial publish uploads only the crates still missing.
set -euo pipefail

cd "$(dirname "$0")/.."

mode=${1:-}
case "$mode" in
published | unpublished) ;;
*)
    echo "usage: $0 published|unpublished" >&2
    exit 2
    ;;
esac

# Sparse index path of a crate: https://doc.rust-lang.org/cargo/reference/registry-index.html#index-files
index_path() {
    local name=${1,,}
    case ${#name} in
    1) echo "1/$name" ;;
    2) echo "2/$name" ;;
    3) echo "3/${name:0:1}/$name" ;;
    *) echo "${name:0:2}/${name:2:2}/$name" ;;
    esac
}

entries=$(mktemp)
trap 'rm -f "$entries"' EXIT

# Workspace members not marked `publish = false`.
cargo metadata --no-deps --format-version 1 |
    jq -r '.packages[] | select(.publish != []) | "\(.name) \(.version)"' |
    while read -r name version; do
        status=$(curl -sS -o "$entries" -w '%{http_code}' \
            "https://index.crates.io/$(index_path "$name")")
        case "$status" in
        200) ;;
        404) : >"$entries" ;;
        *)
            echo "crates.io index returned HTTP $status for $name" >&2
            exit 1
            ;;
        esac

        if [[ $mode == published ]]; then
            if [[ -s $entries ]]; then echo "$name"; fi
        elif ! jq -e --arg v "$version" 'select(.vers == $v)' "$entries" >/dev/null; then
            echo "$name"
        fi
    done
