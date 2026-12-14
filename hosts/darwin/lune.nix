{
  config,
  lib,
  pkgs,
  lune,
  ...
}:
# lune on macOS: on PATH, and `lune tray` in the menu bar. With lune.signed, both
# run from a signed copy in /usr/local/lune instead of the store.
#
# macOS ties a permission (Privacy & Security) to the signature of the app
# that holds it. Nix signs lune ad hoc, and an ad hoc signature is the hash of
# the binary, so each lune update is a new app to macOS. It loses App
# Management, which a switch run in a lune pane needs (see app-management.nix),
# and asks again. The copy is signed with a certificate made on the Mac, and
# such a signature is the certificate plus an identifier, the same in every
# build. Grant lune once and the permission stays through updates.
#
# The key never leaves /var/lib/lune-signing, which only root reads. If it is
# lost, the next switch makes a new one, and lune has to be granted once more.
let
  cfg = config.lune;
  luned = lune.packages.${pkgs.stdenv.hostPlatform.system}.luned;
  signed = "/usr/local/lune/bin";
  keys = "/var/lib/lune-signing";
  openssl = lib.getExe pkgs.openssl;
  rcodesign = lib.getExe pkgs.rcodesign;

  # What a bare `lune` runs from the copy. lune starts luned and lune-mux from
  # the folder its own binary is in, after following links, so these keep them
  # in the copy too.
  links = pkgs.runCommand "lune-signed" {} ''
    mkdir -p $out/bin
    for exe in ${luned}/bin/*; do
      ln -s ${signed}/''${exe##*/} $out/bin/
    done
  '';

  user = config.system.primaryUser;
  # The tray's PATH, as a shell has it: Homebrew's bin first, then systemPath,
  # whose $HOME and $USER launchd would not expand.
  path = [
    "/opt/homebrew/bin"
    (builtins.replaceStrings ["$HOME" "$USER"] [config.users.users.${user}.home user]
      config.environment.systemPath)
  ];
in {
  options.lune.signed = lib.mkEnableOption "running lune from a copy signed with a certificate made on this Mac";

  config = lib.mkMerge [
    {
      # Both `lune` and `luned`, at lune's main.
      environment.systemPackages = [
        (
          if cfg.signed
          then links
          else luned
        )
      ];

      # `lune tray`: the moon in the menu bar, with the count of agents and
      # commands waiting on me. The tray starts luned when none runs, and that
      # luned and its agents keep the tray's environment, so it needs the PATH a
      # shell has: under launchd alone it finds neither git nor the agents.
      launchd.user.agents.lune-tray = {
        inherit path;
        serviceConfig = {
          ProgramArguments = [
            (
              if cfg.signed
              then "${signed}/lune"
              else "${luned}/bin/lune"
            )
            "tray"
          ];
          RunAtLoad = true;
          # Restarts it when it fails, but not after "Quit the tray".
          KeepAlive.SuccessfulExit = false;
          # The menu bar needs the window server, which only a GUI login has.
          LimitLoadToSessionType = "Aqua";
          ProcessType = "Interactive";
        };
      };
    }

    (lib.mkIf cfg.signed {
      # Read by nothing. The copy's path does not change with lune, so this
      # does, and a switch to a new lune still restarts the tray on it.
      launchd.user.agents.lune-tray.serviceConfig.EnvironmentVariables.LUNE_PACKAGE = "${luned}";

      # Before userLaunchd, so the tray restarts on the new copy.
      system.activationScripts.extraActivation.text = ''
        if [ ! -f ${keys}/cert.pem ]; then
          echo "making the certificate that signs lune..." >&2
          mkdir -p ${keys}
          chmod 700 ${keys}
          ${openssl} req -x509 -newkey rsa:2048 -nodes -days 36500 \
            -subj "/CN=lune local signing" \
            -addext "basicConstraints=critical,CA:false" \
            -addext "keyUsage=critical,digitalSignature" \
            -addext "extendedKeyUsage=critical,codeSigning" \
            -keyout ${keys}/key.pem -out ${keys}/cert.pem 2>/dev/null
        fi

        # The copy is remade when lune or the certificate changes.
        stamp="${luned} $(${openssl} x509 -noout -fingerprint -sha256 -in ${keys}/cert.pem)"
        if [ "$(cat ${signed}/.signed 2>/dev/null)" != "$stamp" ]; then
          echo "signing lune into ${signed}..." >&2
          mkdir -p ${signed}
          for exe in ${luned}/bin/*; do
            name=''${exe##*/}
            # A running lune keeps its binary: a new one is renamed over it,
            # never written into it, which would get the running one killed.
            cp -f "$exe" "${signed}/.$name.new"
            chmod 755 "${signed}/.$name.new"
            if ! said=$(${rcodesign} sign \
              --pem-file ${keys}/key.pem --pem-file ${keys}/cert.pem \
              --binary-identifier "io.github.lorenzolfm.$name" \
              "${signed}/.$name.new" 2>&1); then
              echo "$said" >&2
              echo "error: could not sign $name, so lune was not updated" >&2
              exit 1
            fi
            mv -f "${signed}/.$name.new" "${signed}/$name"
          done
          echo "$stamp" > ${signed}/.signed
        fi
      '';
    })
  ];
}
