# The inbox, built with crane: its dependencies build in a derivation of their
# own, which only changes with Cargo.lock. Its tests run with the build;
# passthru.tests has clippy and rustfmt.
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
  cargoArtifacts = craneLib.buildDepsOnly args;
in
craneLib.buildPackage (
  args
  // {
    inherit cargoArtifacts;
    passthru.tests = {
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
