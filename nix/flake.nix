{
  description = "Codex built from this checkout";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/master";
  inputs.crane.url = "github:ipetkov/crane";

  outputs = { self, nixpkgs, crane }:
    let
      pkgs = nixpkgs.legacyPackages.x86_64-linux;
      craneLib = crane.mkLib pkgs;
      src = builtins.dirOf self.outPath;
      manifest = builtins.fromTOML (builtins.readFile ../codex-rs/Cargo.toml);
      workspaceVersion = manifest.workspace.package.version;
      isDev = workspaceVersion == "0.0.0";
      lock = builtins.fromTOML (builtins.readFile ../codex-rs/Cargo.lock);
      etherparse = craneLib.downloadCargoPackage (pkgs.lib.findSingle
        (crate: crate.name == "etherparse") null null lock.package);
      codex = pkgs.codex.overrideAttrs (old: {
        sourceRoot = "source/codex-rs";
        cargoDeps = pkgs.codex.cargoDeps;
        nativeBuildInputs = old.nativeBuildInputs ++ [ pkgs.zstd ];
        postPatch = old.postPatch + pkgs.lib.optionalString isDev ''
          # This checkout downgraded etherparse after the packaged release.
          ln -s ${etherparse} "$cargoDepsCopy/source-registry-0/etherparse-${etherparse.version}"
          cp Cargo.lock "$cargoDepsCopy/Cargo.lock"
        '';
      });

      # Use the same Cargo flags and native libraries for both builds.
      cargoArtifacts = codex.overrideAttrs (old: {
        pname = "codex-deps";
        src = craneLib.mkDummySrc {
          inherit src;
          extraDummyScript = "cp ${../codex-rs/Cargo.lock} $out/codex-rs/Cargo.lock";
        };
        patches = [];
        nativeBuildInputs = old.nativeBuildInputs ++ [ craneLib.installCargoArtifactsHook ];
        installPhase = "prepareAndInstallCargoArtifactsDir";
        dontFixup = true;
        doInstallCheck = false;
      });
    in {
      packages.x86_64-linux.codex-patched = codex.overrideAttrs (final: old: {
        inherit src cargoArtifacts;
        version = if isDev then "0.0.0-dev.g${self.shortRev or self.dirtyShortRev}" else workspaceVersion;
        postPatch = old.postPatch + pkgs.lib.optionalString isDev ''
          substituteInPlace Cargo.toml --replace-fail 'version = "0.0.0"' 'version = "${final.version}"'
        '' + ''
          # Nixpkgs copies the vendor tree with fresh timestamps. Match Crane's archive.
          find "$cargoDepsCopy" -exec touch -h -d @1 {} +
        '';
        buildCommit = self.rev or (builtins.substring 0 40 self.dirtyRev);
        nativeBuildInputs = old.nativeBuildInputs ++ [ craneLib.inheritCargoArtifactsHook ];
      });
    };
}
