# The work Mac. Everything both Macs share is in ../darwin. No linux-builder or
# sops here, and none of the personal casks.
{
  lib,
  pkgs,
  ...
}: {
  imports = [
    ../darwin/configuration.nix
    # Switches from Ghostty and from lune panes took App Management from each
    # other on every rebuild; these two keep both granted.
    ../darwin/app-management.nix
    ./garimpo.nix
    ./ships.nix
  ];

  lune.signed = true;

  environment.systemPackages = [
    pkgs.awscli2
    pkgs.slack
    pkgs.uv
    pkgs.agent-browser
    pkgs.infisical
  ];

  homebrew.casks = ["granola"];

  # Oneleet's agent checks the firewall (below) and the screen lock. Oneleet
  # itself is installed from its own .pkg: it is in neither nixpkgs nor
  # Homebrew, and it runs root daemons and updates itself.
  #
  # Oneleet wants the Mac locked within 10 minutes of going idle: display
  # sleep plus the password delay (10 s, from ../darwin) must stay under that.
  power.sleep.display = lib.mkForce 5;

  # darwin-rebuild picks the flake config by LocalHostName, so this has to
  # match darwinConfigurations.work-macbook for a bare `darwin-rebuild switch`.
  networking = {
    hostName = "work-macbook";
    localHostName = "work-macbook";
    computerName = "work-macbook";
    applicationFirewall.enable = true;
  };

  # The work Mac is on the work tailnet, not the personal one, so reach the
  # desktop over the home LAN. Pinning the router-reserved IP avoids mDNS over
  # Wi-Fi, where wired-to-wireless multicast drops break nixos.local lookups.
  programs.ssh.extraConfig = ''
    Host nixos nixos.local
      HostName 10.0.1.3
      User lorenzo
      IdentityFile ~/.ssh/id_ed25519
  '';
}
