{
  nix.settings = {
    extra-substituters = ["https://garimpo-cache.tail174781.ts.net/cache/main"];
    extra-trusted-public-keys = ["main:78EdGPirmAhcZ+VVo9zXvOKCTvergKhs3fBBcIQhZgY="];
    connect-timeout = 5;
    fallback = true;
  };
}
