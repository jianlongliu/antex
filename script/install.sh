#!/usr/bin/env bash
# Install the latest stable antex on Arch Linux x86_64 or macOS Apple Silicon.
#
#   curl -fsSL https://raw.githubusercontent.com/jianlongliu/antex/master/script/install.sh | bash
#   ./script/install.sh --dry-run
#
# Ante itself is not installed by this script; install it first.
set -euo pipefail

REPO="jianlongliu/antex"
DRY_RUN=0
[ "${1:-}" = "--dry-run" ] && DRY_RUN=1

die() {
    echo "antex: $*" >&2
    exit 1
}

need() {
    command -v "$1" >/dev/null 2>&1 || die "missing $1"
}

need curl
need uname

# /releases/latest redirects to the tag page, so this does not consume the
# unauthenticated API quota and never picks a prerelease.
tag=$(curl -fsSI "https://github.com/$REPO/releases/latest" \
    | sed -n 's|^[Ll]ocation: .*/tag/\([^[:space:]]*\).*|\1|p' \
    | tr -d '\r')
[ -n "$tag" ] || die "cannot read the latest stable tag; download manually from https://github.com/$REPO/releases"
ver=${tag#v}

os=$(uname -s)
arch=$(uname -m)
case "$os-$arch" in
    Linux-x86_64)
        asset="antex-$ver-1-x86_64.pkg.tar.zst"
        installer=arch
        ;;
    Darwin-arm64)
        asset="antex-$ver-macos-arm64.tar.gz"
        installer=macos
        ;;
    *)
        die "untested platform: $os $arch (supported: Arch Linux x86_64, macOS arm64)"
        ;;
esac

url="https://github.com/$REPO/releases/download/$tag/$asset"
echo "latest stable: $tag"
echo "asset: $asset"

if [ "$DRY_RUN" = 1 ]; then
    echo "dry run: nothing downloaded or installed"
    exit 0
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

curl -fL --retry 3 -o "$tmp/$asset" "$url"
if curl -fsSL -o "$tmp/SHA256SUMS" "https://github.com/$REPO/releases/download/$tag/SHA256SUMS"; then
    line=$(grep -F "  $asset" "$tmp/SHA256SUMS" || true)
    [ -n "$line" ] || die "SHA256SUMS does not list $asset"
    if command -v sha256sum >/dev/null 2>&1; then
        (cd "$tmp" && printf '%s\n' "$line" | sha256sum -c -)
    elif command -v shasum >/dev/null 2>&1; then
        (cd "$tmp" && printf '%s\n' "$line" | shasum -a 256 -c -)
    else
        echo "antex: sha256sum/shasum not found; skipping checksum" >&2
    fi
else
    echo "antex: SHA256SUMS not found; skipping checksum" >&2
fi

case "$installer" in
    arch)
        need pkexec
        need pacman
        echo "installing $asset (root required)"
        pkexec pacman -U "$tmp/$asset"
        ;;
    macos)
        need tar
        install -d "$HOME/.local/bin"
        tar -xzf "$tmp/$asset" -C "$tmp"
        # Install the two binaries explicitly: `bin/*` would dereference the
        # opencode2 symlink into a full-size copy.
        install -m 755 "$tmp/antex-$ver-macos-arm64/bin/antex" \
            "$tmp/antex-$ver-macos-arm64/bin/antex-tui" "$HOME/.local/bin/"
        ln -sfn antex-tui "$HOME/.local/bin/opencode2"
        xattr -c "$HOME/.local/bin/antex" 2>/dev/null || true
        # Folder-access grants (Documents/Desktop/Downloads) are keyed to the
        # code signature. CI builds are ad-hoc signed, so every upgrade counts
        # as a new program; re-signing with a local identity keeps the
        # designated requirement stable across upgrades.
        if [ -n "${ANTEX_SIGN_IDENTITY:-}" ]; then
            command -v codesign >/dev/null 2>&1 || die "ANTEX_SIGN_IDENTITY is set but codesign is missing"
            codesign --force --sign "$ANTEX_SIGN_IDENTITY" \
                --identifier dev.jianl.antex "$HOME/.local/bin/antex"
            echo "signed with $ANTEX_SIGN_IDENTITY"
        fi
        echo "installed to $HOME/.local/bin"
        case ":$PATH:" in
            *":$HOME/.local/bin:"*) ;;
            *) echo "note: $HOME/.local/bin is not on PATH" ;;
        esac
        ;;
esac

echo "done. run antex; Ante must already be installed."
