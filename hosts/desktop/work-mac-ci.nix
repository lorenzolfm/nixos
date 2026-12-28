# Lets the work Mac run Garimpo jobs (../work-macbook/garimpo.nix). It is on the
# work tailnet, so this desktop opens an ssh tunnel to it over the home LAN. The
# tunnel ends at a proxy here that passes on only the worker's calls, never at
# the server itself, so nothing else on that Mac can use Garimpo.
{
  config,
  lib,
  pkgs,
  ...
}: let
  socket = "/run/garimpo-worker-calls/socket";
  # Its name on the home LAN, as its address there can change when it restarts.
  workMac = "work-macbook.local";
  conf = import ./worker-calls.nix {
    inherit pkgs socket;
    server = "garimpo-grpc.tail174781.ts.net:50051";
  };
  # The network can be gone for hours after a power cut, so never give up.
  forever = {
    wantedBy = ["multi-user.target"];
    wants = ["network-online.target"];
    after = ["network-online.target" "tailscaled.service"];
    startLimitIntervalSec = 0;
  };
in {
  programs.ssh.knownHosts.${workMac}.publicKey = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILRLvDM1v7VQg9FF7b8MjdvoAlxRiiW6f+jg9kzi4xmP";

  systemd.services = {
    garimpo-worker-calls =
      forever
      // {
        description = "Garimpo's worker calls, and no others, for the work Mac";
        serviceConfig = {
          ExecStart = "${lib.getExe pkgs.nginx} -e stderr -c ${conf}";
          Restart = "always";
          RestartSec = 15;
          DynamicUser = true;
          PrivateTmp = true;
          RuntimeDirectory = "garimpo-worker-calls";
        };
      };

    work-mac-ci-tunnel =
      forever
      // {
        description = "Tunnel that brings Garimpo's worker calls to the work Mac";
        bindsTo = ["garimpo-worker-calls.service"];
        after = forever.after ++ ["garimpo-worker-calls.service"];
        serviceConfig = {
          User = "lorenzo";
          ExecStart = lib.escapeShellArgs [
            (lib.getExe config.programs.ssh.package)
            "-NT"
            "-oBatchMode=yes"
            "-oControlPath=none"
            "-oConnectTimeout=10"
            "-oExitOnForwardFailure=yes"
            "-oServerAliveInterval=30"
            "-oServerAliveCountMax=3"
            "-R127.0.0.1:50151:${socket}"
            "ships@${workMac}"
          ];
          Restart = "always";
          RestartSec = 15;
        };
      };
  };
}
