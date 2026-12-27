#!/usr/bin/env bash
# The steps of the Release workflow, one subcommand each. All read the version
# tag from `TAG` (e.g. `v0.1.0`).
#
#   scripts/release.sh check-tag       tag is vX.Y.Z[-pre] and every crate is at it
#   scripts/release.sh semver          cargo semver-checks against crates.io
#   scripts/release.sh publish         publish crate versions not on crates.io yet
#   scripts/release.sh github-release  create the GitHub release for the tag
set -euo pipefail

cd "$(dirname "$0")/.."

: "${TAG:?TAG must name the version tag, e.g. v0.1.0}"

# Prints `scripts/registry.sh <mode>` as `--package=<name>` arguments. Runs the
# lookup in the foreground, so a failed lookup fails the step rather than
# reading as an empty list.
registry_packages() {
    local out name
    # `|| return`: `set -e` does not reach into command substitutions.
    out=$(scripts/registry.sh "$1") || return
    for name in $out; do
        echo "--package=$name"
    done
}

# The release is named after the tag, so the tag must be a version and match
# the version of every crate it publishes.
check_tag() {
    if [[ ! $TAG =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
        echo "::error::$TAG is not a version tag (vX.Y.Z[-pre])"
        return 1
    fi

    local crates status=0 name version
    crates=$(cargo metadata --no-deps --format-version 1 |
        jq -r '.packages[] | select(.publish != []) | "\(.name) \(.version)"')
    while read -r name version; do
        if [[ v$version != "$TAG" ]]; then
            echo "::error::$name is at $version, but the tag is $TAG"
            status=1
        fi
    done <<<"$crates"
    return "$status"
}

# Compares against the last release on crates.io, so a breaking change without
# the matching version bump stops the release before publishing. A crate with
# no published version yet has no baseline and is skipped.
semver() {
    local packages
    packages=$(registry_packages published)
    if [[ -z $packages ]]; then
        echo "No crate is on crates.io yet; nothing to compare against."
        return 0
    fi
    # The UI features are exclusive; `twite_any_ui` lets every feature build,
    # for rustc and for rustdoc, which semver-checks reads the API with.
    # shellcheck disable=SC2086 # one `--package=<name>` per word
    RUSTFLAGS="${RUSTFLAGS:-} --cfg twite_any_ui" \
        RUSTDOCFLAGS="${RUSTDOCFLAGS:-} --cfg twite_any_ui" \
        cargo semver-checks --all-features $packages
}

# Publishes, in dependency order, every workspace crate whose version is not on
# crates.io yet, waiting for each to land in the index before publishing
# dependents. Crates already published are skipped, so a rerun after a partial
# publish finishes the rest.
publish() {
    local packages
    packages=$(registry_packages unpublished)
    if [[ -z $packages ]]; then
        echo "Every crate version is already on crates.io."
        return 0
    fi
    # shellcheck disable=SC2086 # one `--package=<name>` per word
    cargo publish --locked $packages
}

# Creates the GitHub release for the tag. Skips a release that already exists,
# so a full rerun works, and refuses a tag that no longer names the commit this
# run published (`GITHUB_SHA`).
github_release() {
    : "${GITHUB_SHA:?GITHUB_SHA must name the published commit}"

    local tagged
    tagged=$(gh api "repos/{owner}/{repo}/commits/$TAG" --jq .sha)
    if [[ $tagged != "$GITHUB_SHA" ]]; then
        echo "::error::$TAG now points to $tagged, but this run published $GITHUB_SHA"
        return 1
    fi

    if gh release view "$TAG" >/dev/null 2>&1; then
        echo "Release $TAG already exists."
        return 0
    fi
    gh release create "$TAG" --verify-tag --title "Release $TAG" --generate-notes
}

case "${1:-}" in
check-tag) check_tag ;;
semver) semver ;;
publish) publish ;;
github-release) github_release ;;
*)
    echo "usage: $0 check-tag|semver|publish|github-release" >&2
    exit 2
    ;;
esac
