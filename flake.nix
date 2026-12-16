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
          system: f nixpkgs.legacyPackages.${system}
        );
    in
    {
      packages = forAllSystems (pkgs: rec {
        inbox = pkgs.callPackage ./nix/package.nix { craneLib = crane.mkLib pkgs; };
        default = inbox;
        # A directory of Hermes skills, for skills.external_dirs.
        hermes-skill = pkgs.runCommandLocal "inbox-hermes-skill" { } ''
          mkdir $out
          cp -r ${./skill} $out/inbox
        '';
      });

      nixosModules = {
        inbox =
          { lib, pkgs, ... }:
          {
            imports = [ ./nix/module.nix ];
            services.inbox.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.inbox;
          };
        default = self.nixosModules.inbox;
      };

      checks = forAllSystems (
        pkgs:
        let
          inherit (self.packages.${pkgs.stdenv.hostPlatform.system}) inbox;
        in
        inbox.tests
        // {
          inherit inbox;
          nixos = pkgs.testers.runNixOSTest (import ./nix/test.nix self.nixosModules.inbox);
        }
      );

      devShells = forAllSystems (pkgs: {
        default = (crane.mkLib pkgs).devShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.inbox ];
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt-tree);
    };
}
