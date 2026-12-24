{
  description = "Codex with a resume picker shared across local accounts";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/master";

  outputs = { nixpkgs, ... }:
    let
      pkgs = nixpkgs.legacyPackages.x86_64-linux;
    in {
      packages.x86_64-linux.codex-patched = pkgs.codex.overrideAttrs (old: {
        postPatch = old.postPatch + ''
          substituteInPlace tui/src/resume_picker.rs --replace-fail "current_account_only: true," "current_account_only: false,"
        '';
      });
    };
}
