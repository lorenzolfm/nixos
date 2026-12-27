# What both Macs' Garimpo workers share. Each host sets the name, the server and
# the token, and its extra label.
{
  config,
  garimpo,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.garimpo-worker;
  account = "_garimpo";
  id = 490;
  # Keep this patch with the Garimpo pin until the worker can bind its gRPC
  # channel, carry Nix limits into jobs and inhibit idle sleep per lease.
  worker = garimpo.packages.aarch64-darwin.garimpo-worker.overrideAttrs (old: {
    patches = (old.patches or []) ++ [./garimpo-worker.patch];
    GARIMPO_NIX_LIMITS = ''
      cores = ${toString cfg.resources.nixCores}
      max-jobs = ${toString cfg.resources.nixMaxJobs}
    '';
  });
in {
  imports = [garimpo.darwinModules.garimpo-worker];

  users = lib.mkIf cfg.enable {
    knownGroups = [account];
    groups.${account} = {
      gid = id;
      description = "Garimpo CI";
    };
    knownUsers = [account];
    users.${account} = {
      uid = id;
      gid = id;
      home = cfg.stateDir;
      isHidden = true;
      shell = "/usr/bin/false";
    };
  };

  # nix-darwin otherwise skips a mismatched account and continues activation.
  system.checks.text = lib.mkIf cfg.enable ''
    for record in "Users UniqueID" "Groups PrimaryGroupID"; do
      read -r directory field <<< "$record"
      dscl . -list "/$directory" "$field" | awk '
        ($1 == "${account}") != ($2 == ${toString id}) {
          print "Garimpo identity conflict:", $0 > "/dev/stderr"
          exit 1
        }
      '
    done
  '';

  services.garimpo-worker = {
    preset = "workstation";
    mode = "daemon";
    user = account;
    group = account;
    # /var is a symlink to /private/var. Jobs run under this path, and some builds
    # (askama in uniffi_bindgen) break when it is not canonical.
    stateDir = "/private/var/lib/garimpo-worker";
    environment.HOME = cfg.stateDir;
    labels = ["aarch64-darwin"];
    maxConcurrency = 1;
    availabilityGate = {
      enable = true;
      requireAcPower = false;
      # The Moonlander shared with the desktop keeps resetting the Mac's HID
      # idle time, so an idle gate never opens. Jobs keep the workstation
      # preset's background QoS, nice 19 and Nix caps instead.
      minIdleSeconds = null;
    };

    package = import ./gated-worker.nix {
      inherit pkgs worker;
      # A server on loopback is the end of an ssh tunnel, not a tailnet peer.
      tailscale =
        if lib.hasPrefix "http://127.0.0.1:" cfg.serverUrl
        then null
        else config.services.tailscale.package;
    };
  };
}
