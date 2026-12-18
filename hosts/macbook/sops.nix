# The Mac's secrets, decrypted at activation with an age key made from its SSH
# host key (recipient `macbook` in .sops.yaml), so there is no key file to keep.
{
  config,
  lib,
  ...
}: let
  # sops-nix validates keys at build time. Enable the daemon only once its
  # encrypted pairing token has been added to this host.
  hasToken =
    lib.any (lib.hasPrefix "garimpo-worker-token: ENC[")
    (lib.splitString "\n" (builtins.readFile ./secrets.yaml));
in {
  sops = {
    defaultSopsFile = ./secrets.yaml;
    age.sshKeyPaths = ["/etc/ssh/ssh_host_ed25519_key"];
    secrets.garimpo-worker-token = lib.mkIf hasToken {
      owner = config.services.garimpo-worker.user;
      group = config.services.garimpo-worker.group;
      mode = "0400";
    };
  };
}
