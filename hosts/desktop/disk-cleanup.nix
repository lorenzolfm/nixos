# Every-5-minute pressure-driven cleanup for safe Nix and Rust artifacts.
#
# Runs as root so it can prune old NixOS system generations and stale
# /tmp/nix-* and /tmp/*mutants* dirs; everything under /home/lorenzo and desktop
# notifications drop privileges to `lorenzo`. Quiet when free space is at or
# above the target (150 GiB / 15% free); logs to journald and notifies via
# libnotify when space is freed.
#
# Below the 60 GiB emergency floor, Rust target/ dirs of running lune flows,
# open shells and active Cargo builds are deleted too (largest first, until
# free space is back at 60 GiB): a failed build that reruns beats a full disk.
#
# Every run, whatever the free space, first removes the test databases that `dev
# test` left in /dev/shm for worktrees that are merged or gone.
{
  config,
  lib,
  pkgs,
  lune,
  ...
}: let
  user = "lorenzo";
  home = "/home/${user}";
  package = pkgs.callPackage ../../pkgs/disk-cleanup {
    nix = config.nix.package;
    lunePackage = lune.packages.${pkgs.stdenv.hostPlatform.system}.luned;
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
      description = "Clean finished worktrees' test databases, and safe Nix and Rust artifacts when free space falls below target";

      # The timer owns when this runs. Without this, a rebuild that changes the
      # unit would block `nixos-rebuild` on a full GC/cleanup pass.
      restartIfChanged = false;

      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${lib.getExe package} --user ${user} --target-free-gib 150 --emergency-free-gib 60";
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
      description = "Every 5 minutes, clean finished worktrees' test databases and check free disk space";
      wantedBy = ["timers.target"];
      timerConfig = {
        # Every 5 minutes, off :00/:05/... with tight accuracy so free space never
        # stays below the 150 GiB target for more than ~5-6 minutes.
        OnCalendar = "*-*-* *:01/5:00";
        Persistent = true;
        AccuracySec = "15s";
        RandomizedDelaySec = "15s";
        Unit = "disk-cleanup.service";
      };
    };
  };
}
