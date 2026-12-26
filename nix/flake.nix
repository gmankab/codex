{
  description = "Codex built from this checkout";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/master";
  inputs.crane.url = "github:ipetkov/crane";

  outputs = { self, nixpkgs, crane }:
    let
      pkgs = nixpkgs.legacyPackages.x86_64-linux;
      craneLib = crane.mkLib pkgs;
      lock = builtins.fromTOML (builtins.readFile ../codex-rs/Cargo.lock);
      etherparse = craneLib.downloadCargoPackage (pkgs.lib.findSingle
        (crate: crate.name == "etherparse") null null lock.package);
    in {
      packages.x86_64-linux.codex-patched = pkgs.codex.overrideAttrs (old: {
        src = builtins.dirOf self.outPath;
        sourceRoot = "source/codex-rs";
        buildCommit = self.rev or (builtins.substring 0 40 self.dirtyRev);
        cargoDeps = pkgs.codex.cargoDeps;
        postPatch = old.postPatch + ''
          # This checkout downgraded etherparse after the packaged release.
          ln -s ${etherparse} "$cargoDepsCopy/source-registry-0/etherparse-${etherparse.version}"
          cp Cargo.lock "$cargoDepsCopy/Cargo.lock"
          substituteInPlace Cargo.toml --replace-fail 'version = "0.0.0"' 'version = "${old.version}"'
        '';
      });
    };
}
