# shellcheck shell=bash
# What seed-state.sh copies onto a disk image, looked at before anything is
# wiped, mounted or written: a flag that names the wrong thing leaves the
# image as it was. Sourced by seed-state.sh, and by seed-state-mac.sh on the
# Mac's own side, which names a file by the path that was typed and starts no
# container for it. It defines functions and runs nothing; the script that
# sources it defines `die` (its message, exit 1). macOS runs it under
# /bin/bash 3.2 with the BSD tools.

# shellcheck source=scripts/lib/imported-cas.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/imported-cas.sh"

# holds_files <directory> <suffix>: 0 when the directory has a file of that ending.
holds_files() {
    local f
    for f in "$1"/*"$2"; do
        [ ! -f "$f" ] || return 0
    done
    return 1
}

# release_key_check <file>: a release signing key as embra-update reads one
# (crates/embra-update/src/pubkey.rs): PUBLIC KEY blocks, and lines outside
# them, which are ignored. A file with any other PEM block is refused, a
# private key by its name: it is the half that signs, and it stays where
# releases are signed.
release_key_check() {
    local f="$1" begins ends others
    if [ -f "$f" ] && LC_ALL=C grep -q 'PRIVATE KEY' "$f"; then
        die "--update-key '$f' carries a private key: a machine is given the public half alone (openssl pkey -in <key> -pubout)"
    fi
    begins="$(LC_ALL=C grep -c '^-----BEGIN PUBLIC KEY-----' "$f" 2>/dev/null || true)"
    ends="$(LC_ALL=C grep -c '^-----END PUBLIC KEY-----' "$f" 2>/dev/null || true)"
    others="$(LC_ALL=C grep '^-----BEGIN ' "$f" 2>/dev/null | LC_ALL=C grep -vc '^-----BEGIN PUBLIC KEY-----' || true)"
    if [ "${begins:-0}" -lt 1 ] || [ "$begins" != "$ends" ] || [ "$others" -gt 0 ]; then
        die "--update-key '$f' is not a PEM public key (PUBLIC KEY blocks and nothing else)"
    fi
}

# seed_inputs_check <phase 0 data> <intelligence graphs> <seed packs>
#   <certificate authorities> <release key> [<openssl>]: dies on the first
# that is not what its flag copies; an empty one was not asked for. The
# certificates' subjects and fingerprints are listed on stdout.
seed_inputs_check() {
    local phase0="$1" graphs="$2" packs="$3" cas="$4" key="$5" openssl="${6:-}"
    if [ -n "$phase0" ]; then
        [ -d "$phase0" ] || die "--phase0-data '$phase0' is not a directory"
        [ -d "$phase0/wardsondb" ] || die "--phase0-data '$phase0' has no wardsondb/ subdirectory"
    fi
    [ -z "$graphs" ] || holds_files "$graphs" .graph.json || die "--import-dir '$graphs' has no *.graph.json files"
    [ -z "$packs" ] || holds_files "$packs" .knowledge.json || die "--seed-dir '$packs' has no *.knowledge.json files"
    [ -z "$key" ] || release_key_check "$key"
    [ -n "$cas" ] || return 0
    ca_files_check "$cas" "--ca-dir ${cas%/}" "$openssl"
    [ "$CA_FILES_UNFIT" -eq 0 ] || die "--ca-dir '$cas' has $CA_FILES_UNFIT file(s) no machine is given (the lines above); nothing was written.
  Copy the certificates alone into a directory of their own and name that one."
    [ "$CA_FILES_FIT" -gt 0 ] || die "--ca-dir '$cas' has no *.pem or *.crt files"
    echo "$CA_FILES_CERTS certificate(s) in $CA_FILES_FIT file(s) of --ca-dir, which the machine will trust:"
    printf '%s' "$CA_FILES_LINES"
}
