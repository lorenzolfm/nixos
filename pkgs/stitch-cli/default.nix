{
  lib,
  stdenvNoCC,
  fetchurl,
  makeWrapper,
  nodejs,
  versionCheckHook,
}:
# Google's Stitch CLI, for the Loop workspaces. Not in nixpkgs. The npm tarball
# already holds one bundle per binary with zod inside, so there is nothing to
# install next to it. A version bump is a new `version` and `hash`, the
# `dist.integrity` of `npm view @google/stitch`.
stdenvNoCC.mkDerivation (finalAttrs: {
  pname = "stitch-cli";
  version = "0.14.2";

  src = fetchurl {
    url = "https://registry.npmjs.org/@google/stitch/-/stitch-${finalAttrs.version}.tgz";
    hash = "sha512-NGfiHKq+gbFlx8ZRWCDTjVGdWFvPVvqBjJVLs/rWiPOU0KZ3WplhVwgL5I4Sgz+ZrFdQsEO2VD0oTBPRgYmkMg==";
  };

  nativeBuildInputs = [makeWrapper];

  dontBuild = true;

  # The CLI finds its version and bundled skill relative to dist/, so the
  # package stays whole.
  installPhase = ''
    runHook preInstall
    mkdir -p $out/libexec
    cp -r . $out/libexec/stitch-cli
    makeWrapper ${lib.getExe nodejs} $out/bin/stitch \
      --add-flags $out/libexec/stitch-cli/dist/stitch.js
    makeWrapper ${lib.getExe nodejs} $out/bin/stitch-mcp \
      --add-flags $out/libexec/stitch-cli/dist/mcp.js
    runHook postInstall
  '';

  doInstallCheck = true;
  nativeInstallCheckInputs = [versionCheckHook];

  meta = {
    description = "Command line and MCP server for Google Stitch";
    homepage = "https://www.npmjs.com/package/@google/stitch";
    license = lib.licenses.asl20;
    inherit (nodejs.meta) platforms;
    mainProgram = "stitch";
  };
})
