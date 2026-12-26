# Limit peak memory when compiling the large core and TUI crates.
%global _smp_tasksize_proc 4096
%global rustflags_debuginfo 1
%global rustflags_codegen_units 16

Name:           codex
Version:        0.180.0
Release:        15%{?dist}
Summary:        Command-line coding agent for the terminal

# Apache-2.0 for Codex, plus statically linked crates listed in LICENSE.dependencies.
License:        Apache-2.0 AND (Apache-2.0 WITH LLVM-exception) AND 0BSD AND BSD-2-Clause AND BSD-3-Clause AND BSL-1.0 AND CC0-1.0 AND CDLA-Permissive-2.0 AND ISC AND MIT AND MPL-2.0 AND Unicode-3.0 AND Zlib AND bzip2-1.0.6
URL:            https://github.com/openai/codex
Source0:        %{url}/archive/refs/tags/rust-v%{version}.tar.gz#/%{name}-%{version}.tar.gz
# Generate Source1 with rpm/sources.sh before building offline.
# Cargo.lock pins Git revisions unavailable in the Fedora crate registry.
Source1:        %{name}-%{version}-vendor.tar.zst

# Resume sessions across accounts
Patch0:         https://github.com/gmankab/codex/commit/ab05d45bc6935f48520ef948f7b4d3b899dfc4a8.patch
# Trust unlisted directories without prompting or persisting paths
Patch1:         https://github.com/gmankab/codex/commit/d27c9713a58496cc4524942ffb6a6857f265bfec.patch
# Rotate saved accounts on usage limits, preferring available Plus accounts
Patch2:         https://github.com/gmankab/codex/commit/a7ae77c93eb69a317ea36427c6ecf4fffe7572c9.patch
# Recheck quota and resume foreground work when limits reset
Patch3:         https://github.com/gmankab/codex/commit/f4291dc60fd7808d7944e91707a2ea307e50644c.patch
# Reload auth.json with /authreload without restarting Codex
Patch4:         https://github.com/gmankab/codex/commit/97278bab6486b351c35c6c346f472ba9e0ab0e64.patch
# Show live usage limits for all accounts in auth.d
Patch5:         https://github.com/gmankab/codex/commit/3595dab36cf0be908111ceafc8cfdc11707c7690.patch
# Wait for background terminals before powering off when idle or out of quota
Patch6:         https://github.com/gmankab/codex/commit/0414b2de3b85f1a3858ed4b8bce56226a0ae7112.patch
# Move saved account limits to the first /status tab
Patch7:         https://github.com/gmankab/codex/commit/c3ade2dcd70c6007fa3b06e747f3be0c3ea6ee3e.patch

ExclusiveArch:  %{rust_arches}
BuildRequires:  cargo-rpm-macros >= 26
BuildRequires:  rust >= 1.99
BuildRequires:  cargo
BuildRequires:  git-core
BuildRequires:  clang-devel
BuildRequires:  cmake
BuildRequires:  (crate(openssl/default) >= 0.10.82 with crate(openssl/default) < 0.11.0)
BuildRequires:  crate(openssl-macros/default)
BuildRequires:  crate(openssl-sys/default)
BuildRequires:  gcc-c++
BuildRequires:  help2man
BuildRequires:  pkgconfig(libzstd)
BuildRequires:  pkgconfig(oniguruma)
BuildRequires:  pkgconfig(openssl)
BuildRequires:  pkgconfig(sqlite3)
BuildRequires:  protobuf-compiler
BuildRequires:  zstd
Requires:       bubblewrap
Requires:       git-core
Requires:       ripgrep

%description
Codex is an interactive coding agent that can inspect a repository, edit
files and run commands. This build shares local sessions across accounts
and retries interrupted work after usage limits reset. It trusts directories
by default, so project configuration and hooks can run without a prompt.

%prep
%autosetup -n %{name}-rust-v%{version} -p1 -S git
cd codex-rs
tar -xf %{SOURCE1}
# Cargo's generated config redirects both crates.io and pinned Git sources.
%cargo_prep -N
cat vendor.toml >> .cargo/config.toml
# Fedora's OpenSSL bindings use the system crypto policy. Keep the three
# crates together as their versions can differ between Fedora releases.
for crate in openssl openssl-sys openssl-macros; do
    cp -a %{cargo_registry}/$crate-[0-9]* "fedora-$crate"
    sed -i "/^\[patch.crates-io\]/a $crate = { path = \"fedora-$crate\" }" Cargo.toml
done
# The upstream musl targets request a feature Fedora removes.
sed -i '/^openssl-sys = .*"vendored"/c openssl-sys.workspace = true' */Cargo.toml
# Let prost-build use Fedora's protoc.
sed -i '/^protoc-bin-vendored =/d' code-mode-protocol/Cargo.toml
sed -i '/config.protoc_executable/d; s/let mut config =/let config =/' code-mode-protocol/build.rs
%{__cargo} update --offline -p openssl -p openssl-sys -p openssl-macros
# Fedora's help2man splits the UTF-8 nonbreaking hyphen in the search option.
sed -i 's/per‑call/per-call/' tui/src/cli.rs

%build
cd codex-rs
export STABLE_GIT_COMMIT=cc8ab2ea5654c15673ca3095fee461c88429a0c3
export CODEX_BUILD_COMMIT="$STABLE_GIT_COMMIT"
export OPENSSL_NO_VENDOR=1 LIBSQLITE3_SYS_USE_PKG_CONFIG=1
export RUSTONIG_SYSTEM_LIBONIG=1 ZSTD_SYS_USE_PKG_CONFIG=1
export CARGO_PROFILE_RPM_LTO=false
%cargo_build -- --offline -p codex-cli --bin codex
%cargo_vendor_manifest
cd cli
%{cargo_license_summary}
%{cargo_license} > ../LICENSE.dependencies
# Drop build paths and URLs that cargo2rpm renders with " OR " in place of "/".
sed -i -E 's/(: [^ ]+ v[^ ]+) \(.*/\1/' ../LICENSE.dependencies

%install
cd codex-rs
install -Dpm0755 target/rpm/codex %{buildroot}%{_bindir}/codex
mkdir -p %{buildroot}%{_mandir}/man1
help2man -N --version-string="codex %{version}" -n "%{summary}" \
    -o %{buildroot}%{_mandir}/man1/codex.1 target/rpm/codex
iconv -f UTF-8 -t UTF-8 %{buildroot}%{_mandir}/man1/codex.1 > /dev/null
for shell in bash fish zsh; do
    target/rpm/codex completion "$shell" > "$shell.completion"
done
install -Dpm0644 bash.completion %{buildroot}%{_datadir}/bash-completion/completions/codex
install -Dpm0644 fish.completion %{buildroot}%{_datadir}/fish/vendor_completions.d/codex.fish
install -Dpm0644 zsh.completion %{buildroot}%{_datadir}/zsh/site-functions/_codex

%check
export CODEX_HOME="$PWD/test-home"
mkdir -p "$CODEX_HOME"
%{buildroot}%{_bindir}/codex --version | grep -Fx 'codex-cli %{version}'
%{buildroot}%{_bindir}/codex resume --help > /dev/null
for shell in bash fish zsh; do
    test -s "codex-rs/$shell.completion"
done

%files
%license LICENSE NOTICE codex-rs/LICENSE.dependencies codex-rs/cargo-vendor.txt
%doc README.md
%{_bindir}/codex
%{_mandir}/man1/codex.1*
%{_datadir}/bash-completion/completions/codex
%{_datadir}/fish/vendor_completions.d/codex.fish
%{_datadir}/zsh/site-functions/_codex

%changelog
* Fri Jan 01 2027 Codex Packagers - 0.180.0-15
- Resolve Fedora's OpenSSL crate and its companion crates together on Rawhide

* Fri Jan 01 2027 Codex Packagers - 0.180.0-14
- Use Fedora's OpenSSL crate to respect system crypto policy
- Remove build paths from the generated license list

* Fri Jan 01 2027 Codex Packagers - 0.180.0-13
- Refresh patches from the stable branch and use Fedora's protoc
- Remove prebuilt binaries and duplicate native sources from the vendor archive

* Fri Jan 01 2027 Codex Packagers - 0.180.0-12
- Show saved account limits in the first /status tab

* Tue Dec 29 2026 Codex Packagers - 0.180.0-11
- Wait for all background terminals before powering off

* Tue Dec 29 2026 Codex Packagers - 0.180.0-10
- Show /statusall errors in red

* Tue Dec 29 2026 Codex Packagers - 0.180.0-9
- Add /poweroff and /poweroff cancel

* Tue Dec 29 2026 Codex Packagers - 0.180.0-8
- Show usage limits for saved accounts with /statusall

* Tue Dec 29 2026 Codex Packagers - 0.180.0-7
- Resume waiting sessions when ChatGPT restores quota early

* Mon Dec 28 2026 Codex Packagers - 0.180.0-6
- Share account reset times and wake waiting sessions on account changes

* Mon Dec 28 2026 Codex Packagers - 0.180.0-5
- Prefer Plus accounts and retry requests interrupted by an account switch

* Sun Dec 27 2026 Codex Packagers - 0.180.0-4
- Switch saved ChatGPT accounts on usage limits and retry at the earliest reset

* Sun Dec 27 2026 Codex Packagers - 0.180.0-3
- Add /authreload to switch accounts without restarting the CLI

* Sun Dec 27 2026 Codex Packagers - 0.180.0-2
- Show the usage-limit countdown in red

* Sat Dec 26 2026 Codex Packagers - 0.180.0-1
- Package the forked CLI and shell completions
