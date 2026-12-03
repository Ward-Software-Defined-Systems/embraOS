#!/bin/bash
# The aarch64 image: scripts/build-image.sh with --arch aarch64, and whatever
# else is asked (--storage-engine <fjall|rocksdb>, --buildroot-only).
exec "$(dirname "$0")/build-image.sh" --arch aarch64 "$@"
