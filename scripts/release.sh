#!/usr/bin/env bash
# buildwatch release builds (docs/PLAN.md WP13). Builds on remote build hosts, never locally:
#
#   x86_64-unknown-linux-gnu                  on $BW_LINUX_HOST
#   x86_64-pc-windows-gnu (cross, optional)   on $BW_LINUX_HOST, only if x86_64-w64-mingw32-gcc exists
#   aarch64-apple-darwin, x86_64-apple-darwin on $BW_MAC_HOST
#
# Binaries land in dist/ as buildwatch-<version>-<target>[.exe] with SHA256SUMS; each one that
# can run on its build host prints --version there (x86_64 macOS through Rosetta).
#
# Host settings come from the environment or from an untracked ./release.local.env (sourced if
# present; never commit real host names):
#   BW_LINUX_HOST   ssh destination for Linux (and the Windows cross build), e.g. user@buildbox
#   BW_MAC_HOST     ssh destination for macOS; leave empty to skip macOS
#   BW_SSH_OPTS     extra ssh options for both, e.g. "-i ~/.ssh/key -o IdentitiesOnly=yes"
#   BW_LINUX_DIR    remote checkout dir, relative to the remote home (default: worktrees/buildwatch)
#   BW_MAC_DIR      remote checkout dir, relative to the remote home (default: worktrees/buildwatch)
#   BW_LINUX_TARGET_DIR / BW_MAC_TARGET_DIR   remote CARGO_TARGET_DIR, relative to the remote
#                   home (default: <dir>/target)
#
# Usage: scripts/release.sh [linux|windows|macos ...]   (default: all)
set -euo pipefail
cd "$(dirname "$0")/.."
root=$(pwd)

if [ -f "$root/release.local.env" ]; then
    # shellcheck disable=SC1091
    . "$root/release.local.env"
fi

: "${BW_LINUX_HOST:=}"
: "${BW_MAC_HOST:=}"
: "${BW_SSH_OPTS:=}"
: "${BW_LINUX_DIR:=worktrees/buildwatch}"
: "${BW_MAC_DIR:=worktrees/buildwatch}"
: "${BW_LINUX_TARGET_DIR:=$BW_LINUX_DIR/target}"
: "${BW_MAC_TARGET_DIR:=$BW_MAC_DIR/target}"

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
dist="$root/dist"
mkdir -p "$dist"

# shellcheck disable=SC2206
ssh_opts=(-o BatchMode=yes -o ConnectTimeout=8 -o ControlMaster=auto
    -o "ControlPath=$HOME/.ssh/cm-%r@%h:%p" -o ControlPersist=10m $BW_SSH_OPTS)
# shellcheck disable=SC2016  # expanded on the remote side
remote_path='PATH=/usr/local/bin:/opt/homebrew/bin:$HOME/.cargo/bin:$PATH; export PATH'

rsh() { # host command...
    local h=$1
    shift
    # shellcheck disable=SC2029  # the command is built here on purpose
    ssh "${ssh_opts[@]}" "$h" "$remote_path; $*"
}

sync_to() { # host dir
    rsh "$1" "mkdir -p \"\$HOME/$2\""
    rsync -a --delete --exclude target --exclude .git --exclude dist \
        --exclude release.local.env --exclude '*.local.toml' \
        -e "ssh ${ssh_opts[*]}" "$root/" "$1:$2/"
}

fetch() { # host remote-file local-name
    rsync -a -e "ssh ${ssh_opts[*]}" "$1:$2" "$dist/$3"
    echo "release: $3"
}

build_linux() {
    [ -n "$BW_LINUX_HOST" ] || { echo "release: BW_LINUX_HOST not set; skipping linux" >&2; return 0; }
    sync_to "$BW_LINUX_HOST" "$BW_LINUX_DIR"
    local t=x86_64-unknown-linux-gnu
    rsh "$BW_LINUX_HOST" "cd \"\$HOME/$BW_LINUX_DIR\" && \
        CARGO_TARGET_DIR=\"\$HOME/$BW_LINUX_TARGET_DIR\" cargo build --release --locked --target $t && \
        \"\$HOME/$BW_LINUX_TARGET_DIR/$t/release/buildwatch\" --version"
    fetch "$BW_LINUX_HOST" "$BW_LINUX_TARGET_DIR/$t/release/buildwatch" "buildwatch-$version-$t"
}

build_windows() {
    [ -n "$BW_LINUX_HOST" ] || { echo "release: BW_LINUX_HOST not set; skipping windows" >&2; return 0; }
    local t=x86_64-pc-windows-gnu
    if ! rsh "$BW_LINUX_HOST" "command -v x86_64-w64-mingw32-gcc" >/dev/null 2>&1; then
        echo "release: no x86_64-w64-mingw32-gcc on the Linux build host; skipping $t" \
            "(install mingw-w64-gcc there, then rerun 'scripts/release.sh windows')" >&2
        return 0
    fi
    sync_to "$BW_LINUX_HOST" "$BW_LINUX_DIR"
    rsh "$BW_LINUX_HOST" "rustup target add $t >/dev/null && cd \"\$HOME/$BW_LINUX_DIR\" && \
        CARGO_TARGET_DIR=\"\$HOME/$BW_LINUX_TARGET_DIR\" \
        CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
        cargo build --release --locked --target $t"
    fetch "$BW_LINUX_HOST" "$BW_LINUX_TARGET_DIR/$t/release/buildwatch.exe" \
        "buildwatch-$version-$t.exe"
}

build_macos() {
    [ -n "$BW_MAC_HOST" ] || { echo "release: BW_MAC_HOST not set; skipping macos" >&2; return 0; }
    sync_to "$BW_MAC_HOST" "$BW_MAC_DIR"
    local t
    for t in aarch64-apple-darwin x86_64-apple-darwin; do
        rsh "$BW_MAC_HOST" "rustup target add $t >/dev/null && cd \"\$HOME/$BW_MAC_DIR\" && \
            CARGO_TARGET_DIR=\"\$HOME/$BW_MAC_TARGET_DIR\" cargo build --release --locked --target $t"
        local bin="$BW_MAC_TARGET_DIR/$t/release/buildwatch"
        case $t in
            x86_64-*) rsh "$BW_MAC_HOST" "/usr/bin/arch -x86_64 \"\$HOME/$bin\" --version" ;;
            *) rsh "$BW_MAC_HOST" "\"\$HOME/$bin\" --version" ;;
        esac
        fetch "$BW_MAC_HOST" "$bin" "buildwatch-$version-$t"
    done
}

targets=("$@")
[ ${#targets[@]} -gt 0 ] || targets=(linux windows macos)
for t in "${targets[@]}"; do
    case $t in
        linux) build_linux ;;
        windows) build_windows ;;
        macos) build_macos ;;
        *) echo "release: unknown target group '$t' (linux, windows, macos)" >&2; exit 2 ;;
    esac
done

(cd "$dist" && find . -maxdepth 1 -type f -name "buildwatch-$version-*" ! -name '*.sha256' \
    -printf '%f\n' | sort | xargs -r sha256sum >SHA256SUMS)
echo "release: dist/ ($(wc -l <"$dist/SHA256SUMS") binaries, SHA256SUMS)"
