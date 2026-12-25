{
  description = "Codex built from this checkout";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/master";

  outputs = { self, nixpkgs }:
    let
      pkgs = nixpkgs.legacyPackages.x86_64-linux;
    in {
      packages.x86_64-linux.codex-patched = pkgs.codex.overrideAttrs (old: {
        src = builtins.dirOf self.outPath;
        sourceRoot = "source/codex-rs";
        buildCommit = self.rev or (builtins.substring 0 40 self.dirtyRev);
        cargoDeps = pkgs.codex.cargoDeps;
        postPatch = old.postPatch + ''
          # Only workspace dependencies differ from the release lockfile.
          cp Cargo.lock "$cargoDepsCopy/Cargo.lock"
          substituteInPlace Cargo.toml --replace-fail 'version = "0.0.0"' 'version = "${old.version}"'
        '';
      });
    };
}
