# The inbox, built with crane: its dependencies build in a derivation of their
# own, which only changes with Cargo.lock. Deploys build it on small servers, so
# it builds nothing else: its tests are in passthru.tests, with clippy and
# rustfmt.
{
  lib,
  craneLib,
  pkg-config,
  sqlite,
}:
let
  args = {
    src = craneLib.cleanCargoSource ../.;
    strictDeps = true;
    nativeBuildInputs = [ pkg-config ];
    buildInputs = [ sqlite ];
  };
  # Without crane's cargo check of the dependencies, which only clippy uses, and
  # without building the tests' dependencies.
  cargoArtifacts = craneLib.buildDepsOnly (
    args
    // {
      buildPhaseCargoCommand = "cargoWithProfile build --locked";
      doCheck = false;
    }
  );
in
craneLib.buildPackage (
  args
  // {
    inherit cargoArtifacts;
    doCheck = false;
    passthru.tests = {
      test = craneLib.cargoTest (args // { inherit cargoArtifacts; });
      clippy = craneLib.cargoClippy (
        args
        // {
          inherit cargoArtifacts;
          cargoClippyExtraArgs = "--all-targets -- --deny warnings";
        }
      );
      fmt = craneLib.cargoFmt { inherit (args) src; };
    };
    meta = {
      description = "Archives the chats that Matrix bridges deliver to a user, and serves them read-only";
      homepage = "https://github.com/zebreus/inbox";
      license = lib.licenses.agpl3Plus;
      mainProgram = "inbox";
      platforms = lib.platforms.linux;
    };
  }
)
