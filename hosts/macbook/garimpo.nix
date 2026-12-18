{
  config,
  lib,
  pkgs,
  ...
}: let
  # sops-nix validates keys at build time. Leave out both the secret and
  # the agent until the encrypted pairing token is present.
  hasToken =
    lib.any (lib.hasPrefix "garimpo-worker-token: ENC[")
    (lib.splitString "\n" (builtins.readFile ./secrets.yaml));

  # Formerly lorenzolfm/ci. Keep the private pin out of public flake updates.
  garimpo = builtins.getFlake "github:lorenzolfm/garimpo/ae66210830cae14103d74d0438f5724f1b95c68b";
in {
  imports = lib.optional hasToken garimpo.darwinModules.garimpo-worker;

  config = lib.optionalAttrs hasToken {
    sops.secrets.garimpo-worker-token = {
      owner = config.system.primaryUser;
      mode = "0400";
    };

    services.garimpo-worker = {
      enable = true;
      preset = "workstation";
      serverUrl = "http://garimpo.tail174781.ts.net:50051";
      name = "macbook";
      labels = ["macbook" "aarch64-darwin"];
      maxConcurrency = 1;
      tokenFile = config.sops.secrets.garimpo-worker-token.path;
      availabilityGate = {
        enable = true;
        requireAcPower = true;
        minIdleSeconds = 600;
      };

      package = import ./gated-worker.nix {
        inherit pkgs;
        worker = garimpo.packages.aarch64-darwin.garimpo-worker;
      };
    };
  };
}
