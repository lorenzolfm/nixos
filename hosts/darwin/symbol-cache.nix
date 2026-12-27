# Empties macOS's cache of debug symbols once it passes a limit.
#
# coresymbolicationd keeps the symbols of the programs that crash or get
# profiled in one file, and nothing here ever made that file smaller. Tests that
# crash on purpose come from a new binary on every build: on 2026-12-27 it had
# 86 GiB on macbook, where only root can see it. macOS fills it again as needed.
{
  lib,
  pkgs,
  ...
}: let
  package = import ./symbol-cache-limit.nix {inherit pkgs;};
in {
  launchd.daemons.symbol-cache-limit.serviceConfig = {
    ProgramArguments = [(lib.getExe package)];
    StartInterval = 3600;
    LowPriorityIO = true;
    ProcessType = "Background";
    # disk-cleanup.nix rotates this log.
    StandardOutPath = "/var/log/disk-cleanup.log";
    StandardErrorPath = "/var/log/disk-cleanup.log";
  };
}
