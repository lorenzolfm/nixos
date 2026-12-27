# Start lune at boot, before anyone logs in, so its ships go on by themselves
# after a power cut. Lingering starts the user manager without a login.
{
  config,
  pkgs,
  ...
}: let
  user = "lorenzo";

  # A login shell gives luned the PATH that its agents need. A user unit's own
  # finds none of them.
  inLoginShell = script: "${config.programs.fish.package}/bin/fish --login --command 'exec ${script}'";

  # luned takes its ships up again as it starts, and they need GitHub. After a
  # power cut the router can take minutes, so wait for as long as it takes.
  # rate_limit doesn't count against the limit.
  startLune = pkgs.writeShellScript "start-lune" ''
    until timeout 20 gh api rate_limit --silent 2> /dev/null; do
      sleep 5
    done
    # A lune on another machine can have started it over ssh by now.
    lune info > /dev/null 2>&1 && exit
    # In the background: luned takes a session of its own, which the unit's
    # first process can't.
    luned --detached < /dev/null > /dev/null 2>&1 &
    for _ in {1..60}; do
      lune info > /dev/null 2>&1 && exit
      sleep 1
    done
    echo "luned did not answer within a minute" >&2
    exit 1
  '';

  service = {
    wantedBy = ["default.target"];
    # gdm's greeter has a user manager too.
    unitConfig.ConditionUser = user;
    # What these start keeps running in their cgroup, so nothing may stop it:
    # not a rebuild, not the unit's end, not one build running out of memory.
    restartIfChanged = false;
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
      TimeoutStartSec = "infinity";
      KillMode = "process";
      OOMPolicy = "continue";
      OOMScoreAdjust = 100; # The session's score in oom.nix, as lune has.
      TasksMax = "infinity";
    };
  };
in {
  users.users.${user}.linger = true;

  systemd.user.services = {
    lune = pkgs.lib.recursiveUpdate service {
      description = "lune's daemon, once GitHub answers";
      serviceConfig.ExecStart = inLoginShell startLune;
    };

    # The scripts that feed lune new ships are lune's state, not this repo's.
    lune-helpers = pkgs.lib.recursiveUpdate service {
      description = "The scripts that feed lune its ships";
      after = ["lune.service"];
      unitConfig.ConditionFileIsExecutable = "%h/.local/state/lune/Orchestrator/bin/at-boot.sh";
      serviceConfig.ExecStart = inLoginShell "%h/.local/state/lune/Orchestrator/bin/at-boot.sh";
    };
  };
}
