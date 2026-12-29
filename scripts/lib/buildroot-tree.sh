# shellcheck shell=bash
# Buildroot's own tree: which release, held by its commit, and nothing in it
# that is not Buildroot's.
#
# Every stock package's download is checked against a hash that lies in this
# tree, so the tree is the one input all the others hang from. A tag is a name
# that can be moved, and a tree that is there can have been changed: the commit
# is compared on every build, and a changed or an added file stops it.
#
# Sourced by scripts/lib/image-common.sh and scripts/release-update.sh. It
# defines variables and functions and runs nothing.

# The release this tree builds on, and the commit its tag names. The commit
# was read from the tag Buildroot's maintainer signed (`git tag -v`); it moves
# with the release, and the signature is looked at when it does.
#
# 2026.02.3 is the last release of its series: Buildroot keeps one for three
# months, and a long-term one, of which 2027.02 is the next, for three years.
# What a release changes for this image is read before the pin moves: the
# versions buildroot/override.mk sets, each of which would hold an older one
# than the release may bring (Mesa, libdrm, wayland-protocols, OpenSSL,
# OpenSSH, curl, expat), the recipes buildroot/external.mk adds to (WebKit,
# Poppler, openjpeg, sqlite, curl), the kernel's, and its own list of
# advisories for the packages the image has (`make pkg-stats`,
# support/scripts/cve-check), which is read before every release as well.
BUILDROOT_PINNED_VERSION="2026.02.3"
BUILDROOT_PINNED_COMMIT="679b9ead7620bbf193620d1ebf56f53c1764d37a"
BUILDROOT_URL="https://github.com/buildroot/buildroot.git"

# take_buildroot <directory> <release> <commit, or empty> [<url>]: the
# directory holds that release at that commit and nothing else, or the build
# stops. Cloned when it is missing or empty (a container's named volume is an
# empty directory). A clean tree at another commit is taken to the pinned one.
# An output/ that is not that commit's by its own word (name_output) is
# removed first: another release built it, or a run was cut short while it
# removed such a one. Without a commit, for a port to another release, the
# tag's own is taken and said.
take_buildroot() {
    local dir="$1" release="$2" commit="$3" url="${4:-$BUILDROOT_URL}" at named changed built
    if [ ! -d "$dir" ] || [ -z "$(ls -A "$dir" 2>/dev/null)" ]; then
        git clone "$url" "$dir"
    fi
    # A directory without a .git of its own lies in this repository, which git
    # would find instead.
    if [ ! -e "$dir/.git" ]; then
        echo "ERROR: $dir is not a git checkout (it is not empty and has no .git)." >&2
        echo "       Remove or empty it, so that this script can clone Buildroot." >&2
        exit 1
    fi
    if ! git -C "$dir" rev-parse -q --verify "refs/tags/$release^{commit}" >/dev/null 2>&1; then
        git -C "$dir" fetch --tags
    fi
    named="$(git -C "$dir" rev-parse -q --verify "refs/tags/$release^{commit}" || true)"
    if [ -z "$named" ]; then
        echo "ERROR: $dir knows no Buildroot release $release; nothing is built." >&2
        exit 1
    fi
    if [ -z "$commit" ]; then
        commit="$named"
        echo "Buildroot $release has no pinned commit here: its tag names $commit, which is taken"
    elif [ "$named" != "$commit" ]; then
        echo "ERROR: Buildroot's tag $release names $named in $dir, and this tree is pinned to $commit; nothing is built." >&2
        echo "       A release's tag does not move: the tag was changed, there or where it was fetched from ($url)." >&2
        exit 1
    fi
    # Changed and added files, the ones Buildroot itself ignores (output/, dl/,
    # .config) left out.
    changed="$(git -C "$dir" status --porcelain --untracked-files=normal)"
    if [ -n "$changed" ]; then
        echo "ERROR: $dir differs from Buildroot's own tree; nothing is built:" >&2
        printf '%s\n' "$changed" | sed -n -e '1,20s/^/         /p' >&2
        echo "       The recipes and the hashes of every stock package are in that tree. Take the changes out" >&2
        echo "       (git -C $dir stash -u keeps them), or name another directory with BUILDROOT_DIR. Where the" >&2
        echo "       build runs in a container the tree is a Docker volume: docs/BUILD/AARCH64-BUILD.md. A clone" >&2
        echo "       that was cut short looks like this too: remove the tree, and it is cloned again." >&2
        exit 1
    fi
    at="$(git -C "$dir" rev-parse -q --verify HEAD || true)"
    built="$(cat "$dir/output/.embraos-buildroot" 2>/dev/null || true)"
    if [ -e "$dir/output" ] && [ "$built" != "$commit" ]; then
        echo "=== Buildroot: $dir/output is another release's (${built:-it names none}): removing it, for one long full build ==="
        remove_output "$dir"
    fi
    if [ "$at" != "$commit" ]; then
        echo "=== Buildroot: switching $(git -C "$dir" describe --tags --exact-match 2>/dev/null || echo "${at:-an unfinished clone}") -> $release ==="
        git -C "$dir" -c advice.detachedHead=false checkout -q "$commit"
    fi
}

# remove_output <directory>: its output/, the file that names its release
# first. What is left of a removal that was cut short names none, and is
# removed by the next run.
remove_output() {
    rm -f "$1/output/.embraos-buildroot"
    rm -rf "$1/output"
}

# name_output <directory>: output/ says which commit of the tree builds it.
# Called once nothing removes it any more, before the first make. A name that
# is right is left alone: a write that a full disk cut short would cost the
# output at the next run.
name_output() {
    local here
    here="$(git -C "$1" rev-parse HEAD)"
    mkdir -p "$1/output"
    [ "$(cat "$1/output/.embraos-buildroot" 2>/dev/null || true)" = "$here" ] || printf '%s\n' "$here" > "$1/output/.embraos-buildroot"
}
