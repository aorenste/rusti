#!/usr/bin/env bash
# Set up third_party/ submodules as partial+sparse clones.
#
# `git submodule update --init` does a full clone, which would pull ~2GB of
# rust-lang/rust history we don't need. This script does the equivalent with
# --filter=blob:none and a sparse-checkout limited to the directories we use.
#
# Safe to re-run.

set -euo pipefail

repo_root=$(git rev-parse --show-toplevel)
cd "$repo_root"

fetch_submodule() {
    local path="$1"
    local url="$2"
    shift 2
    local sparse_paths=("$@")

    if [ ! -e "$path/.git" ]; then
        echo ">> Partial-cloning $url into $path"
        git clone --filter=blob:none --no-checkout "$url" "$path"
    fi

    echo ">> Configuring sparse-checkout in $path: ${sparse_paths[*]}"
    git -C "$path" sparse-checkout init --cone
    git -C "$path" sparse-checkout set "${sparse_paths[@]}"

    local status_line pinned
    status_line=$(git submodule status "$path")
    pinned=$(echo "$status_line" | awk '{print $1}' | sed 's/^[-+U]//')
    if [ -z "$pinned" ]; then
        echo "!! Could not determine pinned commit for $path" >&2
        return 1
    fi

    echo ">> Fetching pinned commit $pinned"
    git -C "$path" fetch --no-recurse-submodules --filter=blob:none origin "$pinned"
    git -C "$path" checkout --no-recurse-submodules --detach "$pinned"

    echo ">> $path is at $(git -C "$path" rev-parse HEAD)"
}

fetch_submodule third_party/rust https://github.com/rust-lang/rust tests/ui
