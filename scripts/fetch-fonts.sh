#!/bin/bash
# The fonts bundled with the web console, fetched again from their source
# and checked: scripts/fonts.sources names each file's sha256, its place
# under crates/embra-web-ui/assets/fonts/ and its path in Google's fonts
# repository at the commit the list names.
#
#   scripts/fetch-fonts.sh --check   check the committed files against the
#                                    list, offline (what the font contract
#                                    test does too)
#   scripts/fetch-fonts.sh --fetch   fetch every file into a fresh
#                                    directory, check each, then put it in
#                                    place; the licences' copyright and
#                                    reserved-name lines are printed for a
#                                    reader
#
# A fetched file is a download: it lands in a directory of its own and is
# only ever checked by its sha256 and copied, never run.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
LIST="$REPO_ROOT/scripts/fonts.sources"
FONTS="$REPO_ROOT/crates/embra-web-ui/assets/fonts"
mode="${1:-}"
case "$mode" in --check|--fetch) ;; *) echo "usage: $0 --check | --fetch" >&2; exit 2 ;; esac

commit="$(sed -n 's/^commit \([0-9a-f]\{40\}\)$/\1/p' "$LIST")"
[ -n "$commit" ] || { echo "ERROR: $LIST names no commit" >&2; exit 1; }
sha256() { sha256sum "$1" 2>/dev/null | cut -d' ' -f1 || shasum -a 256 "$1" | cut -d' ' -f1; }

failed=0
if [ "$mode" = --fetch ]; then
    work="$(mktemp -d)"
    trap 'rm -rf -- "$work"' EXIT
fi
while read -r digest place remote; do
    case "$digest" in ''|'#'*|commit) continue ;; esac
    if [ "$mode" = --fetch ]; then
        url="https://raw.githubusercontent.com/google/fonts/$commit/$(printf '%s' "$remote" | sed 's/\[/%5B/g; s/\]/%5D/g')"
        mkdir -p "$work/$(dirname "$place")"
        curl -fsS --max-time 120 -o "$work/$place" "$url" || { echo "ERROR: $url could not be fetched" >&2; failed=1; continue; }
        file="$work/$place"
    else
        file="$FONTS/$place"
    fi
    [ -f "$file" ] || { echo "ERROR: $place is missing" >&2; failed=1; continue; }
    have="$(sha256 "$file")"
    [ "$have" = "$digest" ] || { echo "ERROR: $place has sha256 $have; the list names $digest" >&2; failed=1; continue; }
    echo "ok $place"
done < "$LIST"
[ "$failed" = 0 ] || exit 1

if [ "$mode" = --fetch ]; then
    while read -r digest place remote; do
        case "$digest" in ''|'#'*|commit) continue ;; esac
        mkdir -p "$FONTS/$(dirname "$place")"
        cp "$work/$place" "$FONTS/$place"
    done < "$LIST"
    for licence in "$FONTS"/*/OFL.txt; do
        echo "== ${licence#"$FONTS"/}"
        grep -m 2 -E 'Copyright|Reserved Font Name' "$licence" || true
    done
fi
