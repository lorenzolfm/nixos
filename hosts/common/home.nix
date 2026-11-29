# $HOME, from the files in the repository's home/. Home Manager links them on
# every nixos-rebuild / darwin-rebuild switch.
#
# The links point at the `main` worktree, not at a copy in the Nix store, so an
# edit there takes effect without a rebuild, and tools that rewrite their own
# config (lazy.nvim, wt, Claude Code, the skills CLI) can still write it. An
# edit in any other worktree takes effect once it is merged and pulled into
# `main`. Removing that worktree, or switching it off `main`, breaks the links.
{
  lib,
  pkgs,
  ...
}: let
  links = import ./home-links.nix;
  inherit (pkgs.stdenv.hostPlatform) isDarwin isLinux;
in {
  home-manager = {
    useGlobalPkgs = true;
    useUserPackages = true;
    # A file already in the way, such as a leftover Stow link, is renamed to
    # this instead of failing the switch.
    backupFileExtension = "pre-home-manager";

    users.lorenzo = {config, ...}: let
      checkout = "${config.home.homeDirectory}/.config/nixos/main/home";
      link = path: {
        name = path;
        value.source = config.lib.file.mkOutOfStoreSymlink "${checkout}/${path}";
      };
    in {
      home = {
        stateVersion = "26.11";
        # Home Manager's master names its release after the last stable NixOS,
        # so on nixos-unstable the two always differ and this warns every switch.
        enableNixpkgsReleaseCheck = false;
        file = lib.listToAttrs (map link (
          links.common
          ++ lib.optionals isLinux links.linux
          ++ lib.optionals isDarwin links.darwin
        ));
      };
    };
  };
}
