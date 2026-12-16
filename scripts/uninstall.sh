#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
#
# Removes everything scripts/install.sh put in place. Your issues are left
# alone: they live in ~/.config/issuers/, which you can delete yourself.
#
# `cargo uninstall` alone is not enough: it only removes what it recorded in
# ~/.local/bin, and the app's real binary lives in ~/Applications/Issuers.app,
# which cargo never knew about.

set -euo pipefail

root="$HOME/.local"
app="$HOME/Applications/Issuers.app"

for package in issuers issuers-mcp; do
    # Keep going so the bundle is still removed; cargo has said why above.
    cargo uninstall --root "$root" "$package" || echo "  (skipped $package)"
done

if [ -d "$app" ]; then
    /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -u "$app" 2>/dev/null || true
    rm -rf "$app"
    echo "Removed $app"
fi
