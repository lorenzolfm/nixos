# Every-15-minute threshold-triggered cleanup for safe Nix and Rust artifacts.
#
# Runs as root so it can prune old NixOS system generations and stale
# /tmp/nix-* and /tmp/*mutants* dirs; everything under /home/lorenzo and desktop
# notifications drop privileges to `lorenzo`. Quiet when disk usage is below
# 85%; logs to journald and notifies via libnotify when space is freed.
{
  config,
  lib,
  pkgs,
  ...
}: let
  user = "lorenzo";
  home = "/home/${user}";
  package = pkgs.callPackage ../../pkgs/disk-cleanup {
    nix = config.nix.package;
  };
in {
  systemd = {
    # Pre-provision a persistent root-owned lockfile directory with a group-readable
    # lockfile so root systemd runs, manual `sudo disk-cleanup`, and manual user runs
    # contend on the exact same inode via `flock(2)` without granting group write access.
    tmpfiles.rules = [
      "d /run/disk-cleanup 0755 root root -"
      "f /run/disk-cleanup/lock 0640 root wheel -"
    ];

    services.disk-cleanup = {
      description = "Clean safe Nix and Rust artifacts when disk usage is high";

      # The timer owns when this runs. Without this, a rebuild that changes the
      # unit would block `nixos-rebuild` on a full GC/cleanup pass.
      restartIfChanged = false;

      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${lib.getExe package} --user ${user}";
        TimeoutStartSec = "1h";

        Nice = 10;
        IOSchedulingClass = "idle";

        # Keep /home read-only except the exact directories disk-cleanup touches.
        # Do not enable PrivateTmp: cleaning stale /tmp/nix-* requires the host /tmp.
        ProtectHome = "read-only";
        ReadWritePaths = [
          "-${home}/Projects"
          "-${home}/.local/state/nix/profiles"
          "-${home}/.cache/nix"
        ];
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        # Root `nix-collect-garbage` opens the store directly and must
        # unshare(CLONE_NEWNS) to remount the read-only /nix/store writable;
        # denying mount namespaces makes the GC step fail outright.
        RestrictNamespaces = "mnt";
        LockPersonality = true;
        SystemCallArchitectures = "native";
      };
    };

    timers.disk-cleanup = {
      description = "Check disk usage every 15 minutes and clean safe Nix and Rust artifacts";
      wantedBy = ["timers.target"];
      timerConfig = {
        # Every 15 minutes, off :00/:15/:30/:45 to avoid quarter-hour crowding.
        OnCalendar = "*-*-* *:02/15:00";
        Persistent = true;
        RandomizedDelaySec = "1m";
        Unit = "disk-cleanup.service";
      };
    };
  };
}
