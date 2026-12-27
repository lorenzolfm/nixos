{config, ...}: {
  imports = [../darwin/garimpo.nix];

  services.garimpo-worker = {
    enable = config.sops.secrets ? garimpo-worker-token;
    tokenFile = config.sops.secrets.garimpo-worker-token.path or null;
    serverUrl = "http://garimpo-grpc.tail174781.ts.net:50051";
    name = "macbook";
    labels = ["macbook"];
  };
}
