#!/bin/bash
set -euo pipefail
specdir=$(dirname "$0")
spec=$specdir/codex.spec
version=$(rpmspec -q --srpm --qf '%{VERSION}' "$spec")
out=${1:-$(rpm --eval '%{_sourcedir}')}
mkdir -p "$out"
out=$(realpath "$out")
# Export local commits so the package can be tested before pushing the branch.
spectool -P "$spec" | while read -r _ url; do
    patch=${url##*/}
    commit=${patch%.patch}
    if [[ ! -f "$out/$patch" ]] && git -C "$specdir" cat-file -e "$commit^{commit}" 2>/dev/null; then
        git -C "$specdir" format-patch -1 --stdout "$commit" > "$out/$patch"
    fi
done
spectool -g --directory "$out" "$spec"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
tar -xzf "$out/codex-$version.tar.gz" -C "$tmp"
cd "$tmp/codex-rust-v$version/codex-rs"
# Release manifests are versioned, but Cargo.lock retains the workspace placeholder.
sed -i "s/^version = \"$version\"$/version = \"0.0.0\"/" Cargo.toml
cargo vendor --respect-source-config --locked --versioned-dirs vendor-crates > vendor.toml
tar --sort=name --mtime=@0 --owner=0 --group=0 --zstd -cf "$out/codex-$version-vendor.tar.zst" vendor-crates vendor.toml
