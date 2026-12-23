# Stitch CLI, to manage the Stitch Loop workspaces. `stitch login` keeps its
# credentials under ~/.stitch.
{pkgs, ...}: {
  environment.systemPackages = [(pkgs.callPackage ../../pkgs/stitch-cli {})];
}
