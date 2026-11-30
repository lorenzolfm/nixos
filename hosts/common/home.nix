# $HOME, from the files in the repository's home/. Home Manager links them on
# every nixos-rebuild / darwin-rebuild switch.
#
# The links point at the `main` worktree, not at a copy in the Nix store, so an
# edit there takes effect without a rebuild, and tools that rewrite their own
# config (lazy.nvim, wt, Claude Code, the skills CLI) can still write it. An
# edit in any other worktree takes effect once it is merged and pulled into
# `main`. Removing that worktree, or switching it to another branch, breaks or
# redirects the links at once. Nothing notices until the next switch, which
# then fails (checkCheckout below).
#
# Home Manager rather than a hand-written activation script: it backs up what is
# in the way, removes the links an entry no longer names, and does both the same
# way on NixOS and nix-darwin.
{
  config,
  lib,
  pkgs,
  ...
}: let
  user = "lorenzo";
  inherit (pkgs.stdenv.hostPlatform) isDarwin isLinux;
  repo = "${config.users.users.${user}.home}/.config/nixos/main";
  checkout = "${repo}/home";
  git = "${lib.getExe pkgs.git} --no-optional-locks -C ${lib.escapeShellArg checkout}";

  # Tools rewrite their files through the links. A warning, not a failure:
  # lazy.nvim rewrites lazy-lock.json routinely. The system's activation prints
  # it, not Home Manager's: on NixOS that runs in a systemd unit, whose output
  # reaches the journal but not the terminal running the switch. It runs as the
  # user, since git run as root would read the user's repository config, and
  # stays quiet when the checkout is missing, which checkCheckout reports.
  reportDrift = pkgs.writeShellScript "report-home-drift" ''
    dirty=$(${git} status --porcelain -- . 2>/dev/null) || exit 0
    if [ -n "$dirty" ]; then
      echo "warning: these live files under ${checkout} differ from main's last commit, and no gate has checked them" >&2
      echo "(nix flake check ${repo} checks the tracked ones):" >&2
      echo "$dirty" >&2
    fi
  '';
  asUser =
    if isDarwin
    then "/usr/bin/sudo -u ${user} --set-home"
    else "${pkgs.util-linux}/bin/runuser -u ${user} -- ${pkgs.coreutils}/bin/env HOME=${lib.escapeShellArg config.users.users.${user}.home}";
  driftText = "${asUser} ${reportDrift} || true";
in {
  # NIXOS_ACTION is unset when the activation runs at boot, where nobody reads it.
  system.activationScripts.homeDrift = lib.mkIf isLinux ''
    if [ -n "''${NIXOS_ACTION-}" ]; then
      ${driftText}
    fi
  '';
  # After Home Manager's own step, which nix-darwin runs here too.
  system.activationScripts.postActivation = lib.mkIf isDarwin {
    text = lib.mkAfter driftText;
  };

  home-manager = {
    useGlobalPkgs = true;
    useUserPackages = true;
    # A regular file or directory already in the way is renamed to this instead
    # of failing the switch. A symlink in the way is never renamed: one to a
    # file with the same content is replaced, any other fails the switch, so a
    # foreign link (to a directory, say) has to be removed by hand.
    backupFileExtension = "pre-home-manager";

    users.${user} = {
      config,
      lib,
      ...
    }: let
      links = import ./home-links.nix;
      linked =
        links.common
        ++ lib.optionals isLinux links.linux
        ++ lib.optionals isDarwin links.darwin;

      # What a bare `rebuild` reads the flake from: a link made by hand on each
      # host, which must lead to the checkout the links point at.
      flakeLink =
        if isDarwin
        then "/etc/nix-darwin"
        else "/etc/nixos";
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

          # Every branch has nearly every entry, so the loop above passes on
          # one; the links would then serve that branch.
          branch=$(${git} symbolic-ref --quiet --short HEAD) || branch=
          if [ "$branch" != main ]; then
            echo "home-manager: ${checkout} is on ''${branch:-a detached HEAD}, not main. Nothing was linked." >&2
            exit 1
          fi

          # Otherwise the system is built from one checkout and $HOME links into another.
          flake=$(readlink -f ${flakeLink}) root=$(readlink -f ${lib.escapeShellArg repo})
          if [ "$flake" != "$root" ]; then
            echo "home-manager: ${flakeLink} leads to $flake, not $root. Nothing was linked." >&2
            exit 1
          fi
        '';
      };
    };
  };
}
