# $HOME, from the files in the repository's home/. Home Manager links them on
# every nixos-rebuild / darwin-rebuild switch.
#
# The links point at the `main` worktree, not at a copy in the Nix store, so an
# edit there takes effect without a rebuild, and tools that rewrite their own
# config (lazy.nvim, wt, Claude Code, the skills CLI) can still write it. An
# edit in any other worktree takes effect once it is merged and pulled into
# `main`. Removing that worktree, or switching it off `main`, breaks the links,
# and the switch fails instead (checkCheckout below).
#
# Home Manager rather than a hand-written activation script: it backs up what is
# in the way, removes the links an entry no longer names, and does both the same
# way on NixOS and nix-darwin.
{
  home-manager = {
    useGlobalPkgs = true;
    useUserPackages = true;
    # A file already in the way, such as a leftover Stow link, is renamed to
    # this instead of failing the switch.
    backupFileExtension = "pre-home-manager";

    users.lorenzo = {
      config,
      lib,
      pkgs,
      ...
    }: let
      links = import ./home-links.nix;
      inherit (pkgs.stdenv.hostPlatform) isDarwin isLinux;
      linked =
        links.common
        ++ lib.optionals isLinux links.linux
        ++ lib.optionals isDarwin links.darwin;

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
        file = lib.listToAttrs (map link linked);

        # The `home-links` check proves every entry exists in the repository; this
        # proves it exists in the checkout the links point at. Without it, a host
        # whose checkout is elsewhere gets its files renamed to *.pre-home-manager
        # and replaced by dangling links, and the switch reports success.
        activation.checkCheckout = lib.hm.dag.entryBefore ["checkLinkTargets"] ''
          missing=
          for path in ${lib.escapeShellArgs linked}; do
            if [ ! -e ${lib.escapeShellArg checkout}/"$path" ]; then
              echo "home-manager: ${checkout}/$path does not exist." >&2
              missing=1
            fi
          done
          if [ -n "$missing" ]; then
            echo "home-manager: is the checkout at ${checkout}, on main? Nothing was linked." >&2
            exit 1
          fi
        '';
      };
    };
  };
}
