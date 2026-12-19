# The personal Mac. Everything both Macs share is in ../darwin.
{
  imports = [
    ../darwin/configuration.nix
    ../common/attic.nix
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

  programs.ssh.extraConfig = ''
    Host nixos
      HostName nixos.tail174781.ts.net
      User lorenzo
      IdentityFile ~/.ssh/id_ed25519
  '';

  users.users.lorenzo.openssh.authorizedKeys.keys = [
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOKP7Z6l0U3ZQbmfyj6yAD62F16A/gkULyiOlG0fcEEL lorenzo@lorenzo-pc"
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
