{
  config,
  garimpo,
  pkgs,
  ...
}: {
  imports = [garimpo.darwinModules.garimpo-worker];

  services.garimpo-worker = {
    enable = config.sops.secrets ? garimpo-worker-token;
    tokenFile = config.sops.secrets.garimpo-worker-token.path or null;
    preset = "workstation";
    serverUrl = "http://garimpo.tail174781.ts.net:50051";
    name = "macbook";
    labels = ["macbook" "aarch64-darwin"];
    maxConcurrency = 1;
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
}
