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
    # Off the tailnet, wait at most about 5 s and then build locally instead of
    # failing. Both apply to every substituter, not only this one.
    connect-timeout = 5;
    fallback = true;
  };
}
