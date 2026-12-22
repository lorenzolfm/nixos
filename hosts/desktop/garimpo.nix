# Garimpo's second x86_64-linux CI worker. It takes jobs also while the desktop
# is in use (Lorenzo, 2026-12-22), and stops for games, recordings, backups,
# low memory and a full disk. With `garimpo.desktop.requireIdle` it takes jobs
# only after 10 minutes without keyboard or mouse input, or with nobody logged
# in at the screen; input then stops it within seconds and its jobs return to
# the queue.
#
# `sudo garimpo-worker-ctl pause` keeps it stopped until `resume` or a reboot,
# `garimpo-worker-ctl check` says whether it may run now, and
# `journalctl -u garimpo-worker` shows what it did.
#
# It stays off until secrets.yaml has a pairing token. Tokens work once and last
# at most 24 hours, so switch the host and leave it idle within that time:
#
#   garimpo admin pairing-token create --machine desktop
#   sudo env SOPS_AGE_KEY_FILE=/var/lib/sops-nix/key.txt EDITOR=nvim \
#     nix run nixpkgs#sops -- hosts/desktop/secrets.yaml
#
# and add the line `garimpo-worker-token: <token>`.
# The worker then keeps its own credential in its state directory.
{
  config,
  garimpo,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.garimpo-worker;

  # sops-nix checks at build time that every declared secret is in the file.
  hasToken =
    lib.any (lib.hasPrefix "garimpo-worker-token: ENC[")
    (lib.splitString "\n" (builtins.readFile ./secrets.yaml));

  idleSeconds = 600;

  # Passes when every session at the screen is idle. SSH sessions don't count,
  # and neither does the login screen.
  screenIdle = pkgs.writeShellApplication {
    name = "screen-idle";
    runtimeInputs = [pkgs.systemd pkgs.jq];
    text = ''
      loginctl list-sessions --json=short |
        jq -e 'all(.[] | select(.seat != null and (.class | startswith("user"))); .idle)' > /dev/null
    '';
  };

  # Jobs build in the host's nix-daemon, outside the worker's slice, so the
  # slice cannot limit them. The daemon does follow its client's cores and
  # max-jobs. The worker clears its jobs' environment, which leaves the file.
  nixConf = pkgs.runCommand "garimpo-nix.conf" {} ''
    cat ${config.environment.etc."nix/nix.conf".source} > $out
    printf '\n%s\n%s\n' 'cores = 4' 'max-jobs = 1' >> $out
  '';
in {
  imports = [garimpo.nixosModules.garimpo-worker];

  options.garimpo.desktop.requireIdle = lib.mkOption {
    type = lib.types.bool;
    default = false;
    description = "Take jobs only while nobody uses the desktop (10 minutes without input).";
  };

  config = {
    sops.secrets = lib.mkIf hasToken {garimpo-worker-token = {};};

    # The worker module turns on use-cgroups without the experimental feature it
    # needs, and nix-daemon then refuses to start (lorenzolfm/garimpo#558).
    nix.settings.use-cgroups = lib.mkIf cfg.enable (lib.mkForce false);

    services.garimpo-worker = {
      enable = hasToken;
      tokenFile = config.sops.secrets.garimpo-worker-token.path or null;
      preset = "workstation";
      serverUrl = "http://garimpo-grpc.tail174781.ts.net:50051";
      name = "desktop";
      labels = ["desktop" "x86_64-linux" "big"];

      # Half of the 9950X's 32 threads: four jobs with four cores each. The limits
      # below hold for what jobs run outside Nix, all jobs together.
      maxConcurrency = 4;
      resources = {
        cpuQuota = "1600%";
        memoryHigh = "24G";
        memoryMax = "32G";
      };

      # GPU use says nothing here: the compositor alone can pass the module's 15%
      # limit, and the terminal counts as a client.
      availabilityGate = {
        command = lib.mkIf config.garimpo.desktop.requireIdle screenIdle;
        minAvailableMemoryGiB = 16;
        conflictUnits = ["borgmatic.service"];
        # Wheels and gamepads are not input to the compositor.
        vetoProcesses = {
          exact = ["obs"];
          pattern = ["SteamLaunch AppId=" "pcsx2" "duckstation"];
        };
      };

      package = import ./gated-worker.nix {
        inherit pkgs;
        stopTimeoutSeconds = cfg.timeoutStopSec;
        worker = garimpo.packages.${pkgs.stdenv.hostPlatform.system}.garimpo-worker;
      };
    };

    systemd.services.garimpo-worker = lib.mkIf cfg.enable {
      serviceConfig.BindReadOnlyPaths = ["${nixConf}:/etc/nix/nix.conf"];
    };

    # Hyprland doesn't tell logind when it is idle. swayidle does, and takes it
    # back on the first input, when it starts and when it stops. GNOME sets the
    # hint itself.
    #
    # A switch doesn't start new units of graphical-session.target, which refuses
    # manual starts. default.target brings swayidle into a session already running.
    systemd.user.services.swayidle = lib.mkIf (cfg.enable && config.garimpo.desktop.requireIdle) {
      description = "Tell logind when the Hyprland session is idle";
      partOf = ["graphical-session.target"];
      after = ["graphical-session.target"];
      wantedBy = ["graphical-session.target" "default.target"];
      unitConfig.ConditionEnvironment = "XDG_CURRENT_DESKTOP=Hyprland";
      serviceConfig = {
        ExecStart = "${lib.getExe pkgs.swayidle} -w idlehint ${toString idleSeconds}";
        Restart = "always";
        RestartSec = 1;
      };
    };

    # gRPC to Garimpo is plain text, and whoever answers it can run commands as
    # the worker. Never let it leave through anything but the tailnet.
    users.users.${cfg.user} = lib.mkIf cfg.enable {uid = 390;};
    networking.nftables.tables.garimpo-worker = lib.mkIf cfg.enable {
      family = "inet";
      content = ''
        chain output {
          type filter hook output priority filter; policy accept;
          meta skuid ${toString config.users.users.${cfg.user}.uid} tcp dport 50051 oifname != "tailscale0" counter reject with tcp reset
        }
      '';
    };
  };
}
