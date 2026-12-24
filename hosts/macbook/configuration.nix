# The personal Mac. Everything both Macs share is in ../darwin.
{lib, ...}: {
  imports = [
    ../darwin/configuration.nix
    ../common/colab-llm.nix
    ./garimpo.nix
    ./linux-builder.nix
    ./sops.nix
  ];

  # darwin-rebuild picks the flake config by LocalHostName, so this has to
  # match darwinConfigurations.macbook for a bare `darwin-rebuild switch`,
  # which reads the flake from /etc/nix-darwin -> ~/.config/nixos/main.
  networking = {
    hostName = "macbook";
    localHostName = "macbook";
    computerName = "macbook";
  };

  # This Mac runs CI (see garimpo.nix), so it never idles to sleep on the
  # charger, and waits 60 minutes on battery. power.sleep can't tell the two
  # apart, and left battery at 1 minute, so set both after it has run.
  # Closing the lid without an external display still sleeps it.
  system.activationScripts.postActivation.text = lib.mkAfter ''
    /usr/bin/pmset -c sleep 0
    /usr/bin/pmset -b sleep 60
  '';

  # This Mac runs CI and lune flows on a 460 GiB disk, and has lost 38 GiB of
  # free space in 70 minutes. So clean well before the shared 15% (69 GiB), and
  # keep a floor for when everything left to clean is in use.
  diskCleanup = {
    targetFreeGib = 100;
    emergencyFreeGib = 40;
  };

  programs.ssh.extraConfig = ''
    Host nixos
      HostName nixos.tail174781.ts.net
      User lorenzo
      IdentityFile ~/.ssh/id_ed25519
  '';

  users.users.lorenzo.openssh.authorizedKeys.keys = [
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOKP7Z6l0U3ZQbmfyj6yAD62F16A/gkULyiOlG0fcEEL lorenzo@lorenzo-pc"
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDpDOjBNL1Xy1VTmKQ5prOuXqEVFBBAQYzmw09D7CUby lorenzo@work-macbook"
  ];

  # Only what nixpkgs can't provide yet. mullvad-vpn has no macOS build there,
  # obscura-vpn isn't packaged at all, and spotify is behind the cask version:
  # installing it from nixpkgs would downgrade it. claude-duet
  # isn't packaged there either.
  homebrew.casks = [
    "claude-duet"
    "mullvad-vpn"
    "obscura-vpn"
    "spotify"
  ];
}
