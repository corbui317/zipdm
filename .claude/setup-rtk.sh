#!/bin/sh
# Installs rtk (https://github.com/rtk-ai/rtk), Apache-2.0 edition, pinned to v1.4.0.
# Built from source because cloud sessions can't download other repos' release files.
set -e
command -v rtk >/dev/null && rtk gain >/dev/null 2>&1 && exit 0
if [ -w /usr/local/bin ]; then root=/usr/local; else root="$HOME/.local"; fi
cargo install --git https://github.com/rtk-ai/rtk --rev 53db0fe8254ac6589b4c7f8ff8e4d00b880a3a56 --locked --no-default-features --root "$root" rtk
