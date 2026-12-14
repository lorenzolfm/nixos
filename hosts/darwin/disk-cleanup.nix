# Every-15-minute threshold-triggered cleanup for safe Nix and Rust artifacts on
# macOS (shared by macbook and work-macbook).
#
# Runs as a root launchd daemon so it can prune old nix-darwin system
# generations under /nix/var/nix/profiles/system as well as run
# nix-collect-garbage; everything under /Users/lorenzo and macOS notifications
# run as `lorenzo`. Quiet when disk usage is below 85%; logs to
# /var/log/disk-cleanup.log and notifies via terminal-notifier when space is
# freed.
{
  config,
  lib,
  pkgs,
  ...
}: let
  user = config.system.primaryUser;
  package = pkgs.callPackage ../../pkgs/disk-cleanup {
    nix = config.nix.package;
  };
in {
  launchd.daemons.disk-cleanup.serviceConfig = {
    ProgramArguments = [
      "${lib.getExe package}"
      "--user"
      user
    ];
    # Every 15 minutes; launchd coalesces missed runs when the Mac wakes from sleep.
    StartCalendarInterval = [
      {Minute = 2;}
      {Minute = 17;}
      {Minute = 32;}
      {Minute = 47;}
    ];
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
}
