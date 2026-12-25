# Every-5-minute pressure-driven cleanup for safe Nix and Rust artifacts on
# macOS (shared by macbook and work-macbook).
#
# Runs as a root launchd daemon so it can prune old nix-darwin system
# generations under /nix/var/nix/profiles/system as well as run
# nix-collect-garbage; everything under /Users/lorenzo and macOS notifications
# run as `lorenzo`. Quiet while the disk is less than diskCleanup.maxUsedPercent
# full; logs to /var/log/disk-cleanup.log and notifies via terminal-notifier when
# space is freed.
#
# With diskCleanup.emergencyFreeGib, free space below that floor also deletes the
# Rust target/ dirs of running lune flows, open shells and active Cargo builds
# (largest first, until free space is back at the floor), as on the desktop.
{
  config,
  lib,
  pkgs,
  lune,
  ...
}: let
  cfg = config.diskCleanup;
  user = config.system.primaryUser;
  package = pkgs.callPackage ../../pkgs/disk-cleanup {
    nix = config.nix.package;
    lunePackage = lune.packages.${pkgs.stdenv.hostPlatform.system}.luned;
  };
in {
  options.diskCleanup = {
    maxUsedPercent = lib.mkOption {
      type = lib.types.ints.between 1 100;
      default = 85;
      description = ''
        Clean when the disk is this full, until it is less full. Counts every volume of
        the APFS container, as GNU df does; macOS's own df reads a few points lower.
      '';
    };
    emergencyFreeGib = lib.mkOption {
      type = lib.types.ints.unsigned;
      default = 0;
      description = "Below this many GiB free, also delete Rust target/ dirs in use. 0 never does.";
    };
  };

  config = {
    launchd.daemons.disk-cleanup.serviceConfig = {
      ProgramArguments = [
        "${lib.getExe package}"
        "--user"
        user
        "--threshold"
        (toString cfg.maxUsedPercent)
        "--emergency-free-gib"
        (toString cfg.emergencyFreeGib)
      ];
      # Every 5 minutes; launchd coalesces missed runs when the Mac wakes from sleep.
      StartInterval = 300;
      LowPriorityIO = true;
      LowPriorityBackgroundIO = true;
      Nice = 10;
      ProcessType = "Background";
      StandardOutPath = "/var/log/disk-cleanup.log";
      StandardErrorPath = "/var/log/disk-cleanup.log";
    };

    # Pre-provision a reboot-persistent root-owned lockfile directory with a
    # group-readable lockfile so root launchd runs and manual user runs contend
    # on the exact same inode via `flock(2)` without granting group write access.
    system.activationScripts.postActivation.text = lib.mkAfter ''
      install -d -m 0755 -o root -g wheel /var/db/disk-cleanup
      if [ ! -e /var/db/disk-cleanup/lock ]; then
        install -m 0640 -o root -g staff /dev/null /var/db/disk-cleanup/lock
      else
        chown root:staff /var/db/disk-cleanup/lock
        chmod 0640 /var/db/disk-cleanup/lock
      fi
    '';

    # Bound /var/log/disk-cleanup.log via macOS newsyslog (rotate at 1 MiB,
    # keep 3 gzipped archives, N = no daemon to signal for a oneshot job).
    environment.etc."newsyslog.d/disk-cleanup.conf".text = ''
      # logfilename              [owner:group]  mode count size  when  flags
      /var/log/disk-cleanup.log  root:wheel     644  3     1024  *     ZN
    '';
  };
}
