# Limit peak memory when compiling the large core and TUI crates.
%global rustflags_debuginfo 1
%global rustflags_codegen_units 16

Name:           codex
Version:        0.180.0
Release:        11%{?dist}
Summary:        Command-line coding agent for the terminal

# Apache-2.0 for Codex, plus statically linked crates listed in LICENSE.dependencies.
License:        Apache-2.0 AND (Apache-2.0 WITH LLVM-exception) AND 0BSD AND BSD-2-Clause AND BSD-3-Clause AND BSL-1.0 AND CC0-1.0 AND CDLA-Permissive-2.0 AND ISC AND MIT AND MPL-2.0 AND Unicode-3.0 AND Zlib AND bzip2-1.0.6
URL:            https://github.com/openai/codex
Source0:        %{url}/archive/refs/tags/rust-v%{version}.tar.gz#/%{name}-%{version}.tar.gz
# Generate Source1 with rpm/sources.sh before building offline.
# Cargo.lock pins Git revisions unavailable in the Fedora crate registry.
Source1:        %{name}-%{version}-vendor.tar.zst

# Trust unlisted directories without prompting or persisting paths
Patch0:         https://github.com/gmankab/codex/commit/48d53f321541b8a42d2feb8ed6bc8091faa84754.patch
# Resume sessions across accounts
Patch1:         https://github.com/gmankab/codex/commit/63280290f6312827b7c4facf8fff9e0c56603c48.patch
# Show the countdown in red and retry foreground work after the usage limit resets
Patch2:         https://github.com/gmankab/codex/commit/6848c3bcbb3959d0e251a2293274b79e6fff8d6e.patch
# Reload credentials with /authreload and rotate accounts on usage limits
Patch3:         https://github.com/gmankab/codex/commit/e32a83c978197d6c9f2d67e993942616845bccc0.patch
# Retry requests interrupted by an account switch
Patch4:         https://github.com/gmankab/codex/commit/d2cca198c3aa6da270a864abf276e8a9dca29e61.patch
# Prefer available Plus accounts
Patch5:         https://github.com/gmankab/codex/commit/9639d640f75c892211b219050e340cdedbd65192.patch
# Let processes sharing auth.json follow one another when an account hits a limit
Patch6:         https://github.com/gmankab/codex/commit/23718509d250ea876b3716978255d15c0c3c1b41.patch
# Detect early quota resets while waiting
Patch7:         https://github.com/gmankab/codex/commit/ebbf2d80ab1df5337c58f5b2f1e23772d1e5e6e7.patch
# Show live usage limits for all accounts in auth.d
Patch8:         https://github.com/gmankab/codex/commit/98ce1eb0900da60456371dae6c1869b90147d55d.patch
# Schedule a cancellable poweroff after work finishes or all accounts hit limits
Patch9:         https://github.com/gmankab/codex/commit/94796856341ea1e4e766c7f4d9f72b22080a9d96.patch
# Use the TUI error color for account lookup failures
Patch10:        https://github.com/gmankab/codex/commit/b6044182410f926c57b2c44d3455cdf40a0134d7.patch
# Keep /poweroff waiting while Codex background terminals are running
Patch11:        https://github.com/gmankab/codex/commit/65eebcf61935433842c6e2b8f8ffef9bd1447e49.patch

ExclusiveArch:  %{rust_arches}
BuildRequires:  cargo-rpm-macros >= 26
BuildRequires:  rust >= 1.99
BuildRequires:  cargo
BuildRequires:  git-core
BuildRequires:  clang-devel
BuildRequires:  cmake
BuildRequires:  gcc-c++
BuildRequires:  help2man
BuildRequires:  pkgconfig(libzstd)
BuildRequires:  pkgconfig(oniguruma)
BuildRequires:  pkgconfig(openssl)
BuildRequires:  pkgconfig(sqlite3)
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
%cargo_prep -N
cat vendor.toml >> .cargo/config.toml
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
%{cargo_license} > ../LICENSE.dependencies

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
