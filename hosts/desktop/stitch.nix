# Stitch CLI, to manage the Stitch Loop workspaces, and an hourly job that sends
# each workspace the open GitHub issues of its repositories: Loop has no
# connector for them. `stitch login` keeps its credentials under ~/.stitch.
{
  lib,
  pkgs,
  ...
}: let
  stitch-cli = pkgs.callPackage ../../pkgs/stitch-cli {};
  issueSync = pkgs.callPackage ../../pkgs/stitch-issue-sync {inherit stitch-cli;};
in {
  environment.systemPackages = [stitch-cli issueSync];

  systemd.user = {
    services.stitch-issue-sync = {
      description = "Send open GitHub issues to the Stitch Loop workspaces";
      unitConfig.ConditionPathExists = [
        "%h/.stitch/credentials.json"
        "%h/.config/stitch-issue-sync/workspaces.json"
      ];
      serviceConfig = {
        Type = "oneshot";
        ExecStart = lib.getExe issueSync;
        TimeoutStartSec = "20m";
      };
    };

    timers.stitch-issue-sync = {
      description = "Send open GitHub issues to the Stitch Loop workspaces every hour";
      wantedBy = ["timers.target"];
      timerConfig = {
        OnStartupSec = "5m";
        OnUnitActiveSec = "1h";
        RandomizedDelaySec = "5m";
      };
    };
  };
}
