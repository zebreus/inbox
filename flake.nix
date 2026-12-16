{
  description = "Archives the chats that Matrix bridges deliver to a user, and serves them read-only";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      crane,
    }:
    let
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" ] (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ self.overlays.default ];
            }
          )
        );
    in
    {
      overlays.default = final: prev: {
        inbox = final.callPackage ./nix/package.nix { craneLib = crane.mkLib final; };
        inbox-hermes-skill = final.callPackage ./nix/hermes-skill.nix { };
      };

      packages = forAllSystems (pkgs: {
        inherit (pkgs) inbox inbox-hermes-skill;
        default = pkgs.inbox;
      });

      # Its package is pkgs.inbox, from the overlay.
      nixosModules.default = ./nix/module.nix;

      checks = forAllSystems (
        pkgs:
        pkgs.inbox.tests
        // {
          inherit (pkgs) inbox;
          nixos = pkgs.testers.runNixOSTest (import ./nix/test.nix self.nixosModules.default);
        }
      );

      devShells = forAllSystems (pkgs: {
        default = (crane.mkLib pkgs).devShell { inputsFrom = [ pkgs.inbox ]; };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt-tree);
    };
}
