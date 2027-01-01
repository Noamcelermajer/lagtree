#!/bin/sh
# Installs a released lagtree binary on Linux (x86_64) and macOS (x86_64, arm64).
# Needs no root rights.
#
#   curl -fsSL https://raw.githubusercontent.com/Noamcelermajer/lagtree/main/install.sh | sh
#
# Environment variables:
#   LAGTREE_VERSION      version to install, e.g. 0.1.0 (default: the latest release)
#   LAGTREE_INSTALL_DIR  where to put the binary (default: ~/.local/bin)
#   LAGTREE_BASE_URL     where to download from, for mirrors and tests
#                        (default: https://github.com/Noamcelermajer/lagtree/releases)

set -eu

repo_url=https://github.com/Noamcelermajer/lagtree
tmp=
staged=

fail() {
    printf 'lagtree install: %s\n' "$*" >&2
    exit 1
}

has() {
    command -v "$1" >/dev/null 2>&1
}

cleanup() {
    if [ -n "$tmp" ]; then rm -rf "$tmp"; fi
    if [ -n "$staged" ]; then rm -f "$staged"; fi
}

build_hint() {
    printf 'With Rust installed you can build it yourself:\n  cargo install --locked --git %s' "$repo_url"
}

detect_target() {
    os=$(uname -s)
    arch=$(uname -m)
    # A shell running under Rosetta reports x86_64 on an arm64 Mac.
    if [ "$os $arch" = "Darwin x86_64" ] &&
        [ "$(sysctl -n sysctl.proc_translated 2>/dev/null)" = 1 ]; then
        arch=arm64
    fi
    case "$os $arch" in
        "Linux x86_64" | "Linux amd64") echo x86_64-unknown-linux-gnu ;;
        "Darwin x86_64") echo x86_64-apple-darwin ;;
        "Darwin arm64") echo aarch64-apple-darwin ;;
        MINGW* | MSYS* | CYGWIN*)
            fail "this script is for Linux and macOS. On Windows, run this in PowerShell:
  irm https://raw.githubusercontent.com/Noamcelermajer/lagtree/main/install.ps1 | iex"
            ;;
        *)
            fail "there is no prebuilt binary for $os on $arch.
$(build_hint)"
            ;;
    esac
}

download() {
    if has curl; then
        # Redirects must not lead from https to an unencrypted address.
        case "$1" in
            https:*) curl --proto '=https' --retry 3 -fsSL -o "$2" "$1" ;;
            *) curl --retry 3 -fsSL -o "$2" "$1" ;;
        esac
    else
        wget -q -O "$2" "$1"
    fi || fail "could not download $1"
}

sha256_of() {
    if has sha256sum; then
        sha256sum <"$1"
    else
        shasum -a 256 <"$1"
    fi | cut -d ' ' -f 1
}

main() {
    has curl || has wget || fail "curl or wget is needed to download lagtree"
    has sha256sum || has shasum || fail "sha256sum or shasum is needed to verify the download"

    target=$(detect_target)
    base_url=${LAGTREE_BASE_URL:-$repo_url/releases}
    base_url=${base_url%/}
    if [ -n "${LAGTREE_INSTALL_DIR:-}" ]; then
        install_dir=$LAGTREE_INSTALL_DIR
    elif [ -n "${HOME:-}" ]; then
        install_dir=$HOME/.local/bin
    else
        fail "HOME is not set. Choose a directory with LAGTREE_INSTALL_DIR"
    fi

    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM HUP
    tmp=$(mktemp -d)

    # The list of checksums also tells which version the latest release is.
    if [ -n "${LAGTREE_VERSION:-}" ]; then
        tag=v${LAGTREE_VERSION#v}
        download "$base_url/download/$tag/SHA256SUMS.txt" "$tmp/SHA256SUMS.txt"
    else
        tag=
        download "$base_url/latest/download/SHA256SUMS.txt" "$tmp/SHA256SUMS.txt"
    fi
    # Lines look like "<hash>  lagtree-v0.1.0-x86_64-apple-darwin.tar.gz".
    entry=$(grep -E "^[0-9a-f]{64} [ *]lagtree-v[0-9A-Za-z.+-]+-$target\.tar\.gz\$" \
        "$tmp/SHA256SUMS.txt" | head -n 1)
    [ -n "$entry" ] || fail "the release has no archive for $target.
$(build_hint)"
    expected=${entry%% *}
    archive=${entry#* ?}
    if [ -z "$tag" ]; then
        tag=${archive#lagtree-}
        tag=${tag%-"$target".tar.gz}
    fi

    echo "Downloading lagtree $tag for $target"
    download "$base_url/download/$tag/$archive" "$tmp/$archive"
    actual=$(sha256_of "$tmp/$archive")
    [ "$actual" = "$expected" ] || fail "the checksum of $archive is wrong, nothing was installed.
  expected $expected
  got      $actual"

    tar -xzf "$tmp/$archive" -C "$tmp"
    mkdir -p "$install_dir" || fail "cannot create $install_dir"
    install_dir=$(CDPATH='' cd -- "$install_dir" && pwd)

    # Started from its final directory because the temporary one may be mounted noexec,
    # and moved into place last, so that a working installation is never replaced by a
    # binary that does not run here.
    staged=$install_dir/.lagtree-install.$$
    cp "$tmp/${archive%.tar.gz}/lagtree" "$staged" || fail "cannot write to $install_dir"
    chmod 755 "$staged"
    "$staged" --version >/dev/null 2>"$tmp/error" ||
        fail "the downloaded binary does not run on this system, nothing was installed.
$(cat "$tmp/error")
On Linux this usually means that the C library (glibc) is missing or too old.
$(build_hint)"
    mv -f "$staged" "$install_dir/lagtree"
    echo "Installed $install_dir/lagtree"

    case ":${PATH:-}:" in
        *":$install_dir:"*) ;;
        *)
            echo
            echo "$install_dir is not on your PATH. Add this line to your shell profile:"
            # shellcheck disable=SC2016 # $PATH is meant for the profile
            printf '  export PATH="%s:$PATH"\n' "$install_dir"
            ;;
    esac
}

# Last line on purpose: an incomplete download of this script defines functions but
# runs nothing.
main
