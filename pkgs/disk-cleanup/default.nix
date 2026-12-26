{
  lib,
  stdenv,
  rustPlatform,
  runCommand,
  makeWrapper,
  git,
  nix,
  lunePackage ? null,
  libnotify,
  postgresql,
  terminal-notifier,
}:
# Pressure-driven cleanup for safe Nix and Rust artifacts. Packaged with its own
# runtime PATH (git + host nix + optional lune + platform notifier) so systemd
# timers, launchd daemons and interactive shells invoke the exact same binary.
#
# The binary and its wrapper are separate derivations: the tests take minutes,
# and a new lune or nix on the runtime PATH must not run them again.
let
  runtimeBinPaths =
    [
      git
      nix
    ]
    ++ lib.optional (lunePackage != null) lunePackage
    ++ lib.optional stdenv.hostPlatform.isLinux libnotify
    ++ lib.optional stdenv.hostPlatform.isDarwin terminal-notifier;

  meta = {
    description = "Threshold-triggered cleanup for safe Nix and Rust build artifacts";
    platforms = lib.platforms.unix;
    mainProgram = "disk-cleanup";
  };

  unwrapped = rustPlatform.buildRustPackage {
    pname = "disk-cleanup-unwrapped";
    version = "0.1.0";

    src = lib.fileset.toSource {
      root = ./.;
      fileset = lib.fileset.unions [
        ./Cargo.toml
        ./Cargo.lock
        ./src
        ./tests
      ];
    };

    cargoLock.lockFile = ./Cargo.lock;

    # The test database tests, which are Linux only, run real servers.
    nativeCheckInputs =
      [
        git
      ]
      ++ lib.optional stdenv.hostPlatform.isLinux postgresql;

    inherit meta;
  };
in
  runCommand "disk-cleanup-${unwrapped.version}" {
    nativeBuildInputs = [makeWrapper];
    passthru = {inherit unwrapped;};
    inherit meta;
  } ''
    makeWrapper ${lib.getExe unwrapped} $out/bin/disk-cleanup \
      --prefix PATH : ${lib.makeBinPath runtimeBinPaths}
  ''
