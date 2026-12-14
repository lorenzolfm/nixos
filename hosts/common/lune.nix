{
  lib,
  pkgs,
  lune,
  ...
}: {
  # Both `lune` and `luned`, at lune's main. macOS runs a signed copy instead
  # (hosts/darwin/lune.nix).
  environment.systemPackages = lib.mkIf pkgs.stdenv.hostPlatform.isLinux [
    lune.packages.${pkgs.stdenv.hostPlatform.system}.luned
  ];
}
