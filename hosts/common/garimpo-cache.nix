# Garimpo's signed binary cache (lorenzolfm/garimpo#78): what successful
# default-branch CI jobs of lorenzolfm's public projects built. Nothing is
# pushed from these machines by hand. The MacBook's linux-builder VM imports
# this file too, so keep it to nix.settings.
#
# It resolves only on the personal tailnet. The cache reports priority 40, the
# same as cache.nixos.org, which stays first because extra-substituters are
# appended. hosts/macbook/garimpo-worker.patch repeats the URL: change both.
{
  nix.settings = {
    extra-substituters = ["https://garimpo-cache.tail174781.ts.net/cache/main"];
    extra-trusted-public-keys = ["main:78EdGPirmAhcZ+VVo9zXvOKCTvergKhs3fBBcIQhZgY="];
    # Off the tailnet, give up on the cache and build locally instead of failing.
    # These apply to every download, not only this cache's. Flake sources have
    # no fallback, so a GitHub outage that outlasts Nix's 5 default attempts
    # fails the whole evaluation. The price of 10 is a slower give-up: 24 to
    # 41 s measured on an unreachable cache, where 5 attempts took 1 to 6 s.
    connect-timeout = 5;
    fallback = true;
    download-attempts = 10;
  };
}
