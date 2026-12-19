# A GitHub token for Nix, so `nix flake update` is not held to the 60
# unauthenticated API requests an hour per IP address. Past those, every
# `github:` input falls back to its cached revision and nothing updates.
#
# The token is never in the repository or the Nix store, both readable by
# anyone. It lives in a file outside both, made once on each host:
#
#   mkdir -p ~/.config/nix
#   (umask 077; echo "access-tokens = github.com=$(gh auth token)" \
#     > ~/.config/nix/github-token.conf)
#
# The `!` makes a missing file no error, so a host without one still builds.
#
# It is included from the user's nix.conf, never the system's: Nix drops the
# whole system nix.conf, experimental-features included, for any user who
# cannot enter this home, such as Garimpo's worker account on the MacBook.
{config, ...}: let
  home = config.users.users.lorenzo.home;
in {
  home-manager.users.lorenzo.xdg.configFile."nix/nix.conf".text = ''
    !include ${home}/.config/nix/github-token.conf
  '';
}
