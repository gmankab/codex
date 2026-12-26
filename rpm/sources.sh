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
# Fedora supplies protoc, the OpenSSL crates and these native libraries.
rm -rf vendor-crates/{openssl-[0-9]*,openssl-sys-*,openssl-macros-*,openssl-src-*}
rm -rf vendor-crates/{protoc-bin-vendored-*,onig_sys-*/oniguruma,zstd-sys-*/zstd}
# Keep SQLite's Rust bindings.
rm -f vendor-crates/libsqlite3-sys-*/{sqlite3,sqlcipher}/*.[ch]
# Drop prebuilt objects and keep Cargo's checksums for every remaining file.
python3 - <<'PY'
import json
from pathlib import Path

for manifest in Path("vendor-crates").glob("*/.cargo-checksum.json"):
    data = json.loads(manifest.read_text())
    files = data["files"]
    for name in list(files):
        path = manifest.parent / name
        if path.suffix in {".a", ".dll", ".dylib", ".exe", ".lib", ".o", ".obj", ".so"}:
            path.unlink()
        if not path.exists():
            del files[name]
    manifest.write_text(json.dumps(data, separators=(",", ":")))
PY
tar --sort=name --mtime=@0 --owner=0 --group=0 --zstd -cf "$out/codex-$version-vendor.tar.zst" vendor-crates vendor.toml
