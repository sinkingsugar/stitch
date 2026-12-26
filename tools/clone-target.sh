#!/usr/bin/env bash
# Copy-on-write clone of a Cargo target/ directory into a new worktree,
# keeping only artifacts Cargo can reuse across different checkout paths:
# dependency libraries and metadata in deps/ (*.rlib, *.rmeta, *.so, *.dylib,
# *.a, *.d, *.o), build/, .fingerprint/, and native/ across profiles (debug,
# release, and cross-compile target triples).
#
# Skips what Cargo never reuses across worktree paths or that only pins old
# CoW extents: incremental/, examples/, hashed executable binaries and *.dSYM
# bundles in deps/, top-level binaries, and transient dirs (quick/, tmp/, etc.).
#
# Cross-platform: uses `cp -c` on macOS (APFS) and `cp --reflink=auto` on Linux.
set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "usage: $0 <src-target> <dst-target>" >&2
    exit 2
fi

src="$1"
dst="$2"
[ -d "$src" ] || exit 0

if [ "$(uname)" = Darwin ]; then
    cp_file_flag="-c"
    cp_dir_flags=(-cR)
else
    cp_file_flag="--reflink=auto"
    cp_dir_flags=(-R --reflink=auto)
fi

mkdir -p "$dst"

for meta in CACHEDIR.TAG .rustc_info.json; do
    if [ -f "$src/$meta" ]; then
        cp "$cp_file_flag" "$src/$meta" "$dst/$meta"
    fi
done

is_profile_dir() {
    [ -d "$1/deps" ] || [ -d "$1/build" ] || [ -d "$1/.fingerprint" ]
}

clone_profile() {
    local s="$1"
    local d="$2"
    mkdir -p "$d"

    for sub in build .fingerprint native; do
        if [ -d "$s/$sub" ]; then
            cp "${cp_dir_flags[@]}" "$s/$sub" "$d/$sub"
        fi
    done

    if [ -d "$s/deps" ]; then
        mkdir -p "$d/deps"
        find "$s/deps" -maxdepth 1 \( -type f -o -type l \) \
            \( -name '*.rlib' -o -name '*.rmeta' -o -name '*.so' \
               -o -name '*.dylib' -o -name '*.a' -o -name '*.d' -o -name '*.o' \) \
            -exec sh -c 'flag="$1"; out="$2"; shift 2; cp "$flag" "$@" "$out/"' \
                _ "$cp_file_flag" "$d/deps" {} +
    fi
}

for entry in "$src"/*; do
    [ -d "$entry" ] || continue
    name="$(basename "$entry")"
    case "$name" in
        quick|tmp|no-agy-sign-in|doc|package|rls|flycheck*) continue ;;
    esac
    if is_profile_dir "$entry"; then
        clone_profile "$entry" "$dst/$name"
    else
        # Cross-compile target triple dir (e.g. aarch64-apple-ios/{debug,release}).
        for sub in "$entry"/*; do
            [ -d "$sub" ] || continue
            if is_profile_dir "$sub"; then
                clone_profile "$sub" "$dst/$name/$(basename "$sub")"
            fi
        done
    fi
done
