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
        # A certificate without its key is made again: rcodesign given no key
        # would sign ad hoc.
        if [ ! -f ${keys}/cert.pem ] || [ ! -f ${keys}/key.pem ]; then
          echo "making the certificate that signs lune..." >&2
          mkdir -p ${keys}
          chmod 700 ${keys}
          # openssl writes its progress where it writes its errors, so what it
          # said is shown only when it fails.
          if ! said=$(${openssl} req -x509 -newkey rsa:2048 -nodes -days 36500 \
            -subj "/CN=lune local signing" \
            -addext "basicConstraints=critical,CA:false" \
            -addext "keyUsage=critical,digitalSignature" \
            -addext "extendedKeyUsage=critical,codeSigning" \
            -keyout ${keys}/key.pem -out ${keys}/cert.pem 2>&1); then
            echo "$said" >&2
            echo "error: could not make the certificate that signs lune, so the switch stopped here" >&2
            rm -f ${keys}/key.pem ${keys}/cert.pem || true
            exit 1
          fi
        fi

        # The copy is remade when lune or the certificate changes, or when one
        # of its binaries is gone.
        stamp="${luned} $(${openssl} x509 -noout -fingerprint -sha256 -in ${keys}/cert.pem)"
        # What macOS ties a permission to: the identifier and this certificate.
        root=$(${openssl} x509 -noout -fingerprint -sha1 -in ${keys}/cert.pem)
        root=''${root#*=}
        root=''${root//:/}
        root=''${root,,}
        whole=1
        for exe in ${luned}/bin/*; do
          [ -x "${signed}/''${exe##*/}" ] || whole=0
        done
        if [ "$whole" = 0 ] || [ "$(cat ${signed}/.signed 2>/dev/null)" != "$stamp" ]; then
          echo "signing lune into ${signed}..." >&2
          mkdir -p ${signed}
          # Every binary is signed before any is put in place, so a failure
          # leaves the copy as it was, never part old and part new. No
          # time-stamp: it is no use with a certificate made here, and asking
          # Apple's server for one would stop a switch made offline.
          for exe in ${luned}/bin/*; do
            name=''${exe##*/}
            cp -f "$exe" "${signed}/.$name.new"
            chmod 755 "${signed}/.$name.new"
            # rcodesign signs ad hoc, and says nothing, when the key file holds
            # no key it can use, so the result is checked against the
            # certificate.
            if ! said=$(${rcodesign} sign \
              --pem-file ${keys}/key.pem --pem-file ${keys}/cert.pem \
              --binary-identifier "io.github.lorenzolfm.$name" \
              --timestamp-url none \
              "${signed}/.$name.new" 2>&1 &&
              /usr/bin/codesign --verify \
                -R "=identifier \"io.github.lorenzolfm.$name\" and certificate root = H\"$root\"" \
                "${signed}/.$name.new" 2>&1); then
              echo "$said" >&2
              echo "error: could not sign $name, so the switch stopped here and lune was not updated" >&2
              rm -f ${signed}/.*.new || true
              exit 1
            fi
          done
          # A running lune keeps its binary: a new one is renamed over it,
          # never written into it, which would get the running one killed.
          for exe in ${luned}/bin/*; do
            name=''${exe##*/}
            mv -f "${signed}/.$name.new" "${signed}/$name"
          done
          echo "$stamp" > ${signed}/.signed
        fi
      '';
    })
  ];
}
