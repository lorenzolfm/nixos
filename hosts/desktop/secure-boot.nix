# Secure Boot with our own keys: lanzaboote signs the boot loader, the kernel and
# the initrd on every rebuild, so the firmware can refuse everything else.
#
# The keys are made by hand and stay on this machine. Without them a rebuild fails
# when it installs the boot loader:
#   sudo nix run nixpkgs#sbctl -- create-keys
{
  lib,
  pkgs,
  ...
}: {
  # lanzaboote replaces the systemd-boot module, and still installs systemd-boot.
  boot.loader.systemd-boot.enable = lib.mkForce false;
  boot.lanzaboote = {
    enable = true;
    pkiBundle = "/var/lib/sbctl";
  };

  # Lists what is signed and enrols the keys in the firmware.
  environment.systemPackages = [pkgs.sbctl];
}
