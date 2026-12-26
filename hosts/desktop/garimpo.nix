# Garimpo's second x86_64-linux CI worker. It also takes jobs while the desktop
# is in use (Lorenzo, 2026-12-22), but fewer: `ownerBudgets` below. When the
# machine is short of something it takes no new jobs, then gives them back one
# at a time. Games, recordings, backups, very low memory and a very full disk
# stop every job within seconds.
#
# `garimpo-worker-ctl pause [2h]`, `resume` and `status` need no sudo for
# lorenzo, and a reboot ends a pause. `garimpo-worker-ctl check` says whether
# something stops it now, and `journalctl -u garimpo-worker` shows what it did.
#
# It stays off until secrets.yaml has a pairing token. Tokens work once and last
# at most 24 hours, so switch the host within that time:
#
#   garimpo admin pairing-token create --machine desktop --accept person-pushed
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
in {
  imports = [garimpo.nixosModules.garimpo-worker];

  sops.secrets = lib.mkIf hasToken {garimpo-worker-token = {};};

  services.garimpo-worker = {
    enable = hasToken;
    tokenFile = config.sops.secrets.garimpo-worker-token.path or null;
    preset = "workstation";
    serverUrl = "http://garimpo-grpc.tail174781.ts.net:50051";
    name = "desktop";
    labels = ["desktop" "x86_64-linux" "big"];
    owner = "lorenzo";

    # For the 9950X's 32 threads and 60 GB. Builds yield the CPU to everything
    # else, so the cores matter less than the memory, which they can't yield.
    #
    # Garimpo counts the size it expects of each job, so these are not hard
    # limits: a job that builds many derivations runs them side by side, each
    # with the job's cores. In either budget only `pressure` and the slice's
    # MemoryMax, 40 GiB, bound the memory.
    ownerBudgets = {
      # Leaves 8 threads and about 28 GB for what runs with nobody there, such
      # as agents. Raised from 6 jobs on 2026-12-26: a typical job uses less than
      # one core, so jobs queued for a slot while most of the 24 cores were free.
      # Cores, memory and `pressure` still hold back what doesn't fit.
      away = {
        cores = 24;
        memoryMiB = 32 * 1024;
        maxJobs = 10;
      };
      # Half the threads and two fifths of the memory: four jobs of the
      # expected size, with about 36 GB left for a browser, editors and local
      # builds. Raised from 8 cores, 12 GiB and 2 jobs on 2026-12-23 so CI keeps
      # up while Lorenzo works at the desk.
      present = {
        cores = 16;
        memoryMiB = 24 * 1024;
        maxJobs = 4;
      };
    };

    # Nightly mutation runs (lorenzolfm/garimpo#533), too big for homelab-2. A run
    # counts against `ownerBudgets`, and starts only from a schedule or slot on
    # the capacity unit `desktop`. ghcr.io serves both images without a login.
    batch = {
      enable = true;
      images = [
        "ghcr.io/lorenzolfm/garimpo-mutants:main"
        "ghcr.io/lorenzolfm/elo-mutants:main"
      ];
    };

    # earlyoom may kill from about 3 GiB available, so give jobs back well before
    # that. Garimpo's own limits, 4 and 2 GiB, would come too late.
    pressure = {
      memoryAvailableMiB = {
        hold = 12 * 1024;
        shed = 8 * 1024;
      };
      # Garimpo's defaults, written out because the module derives the disk use
      # that starts garbage collection, 75%, from `hold`.
      diskUsedPercent = {
        hold = 80;
        shed = 85;
      };
      # Host I/O pressure is not a disk signal here: Ghostty and Vicinae wait in
      # io_uring, which the kernel counts as I/O stall, so it reads about 90%
      # with idle disks and held every job back (2026-12-22). Keep only a
      # saturated disk as a stop; limits must stay under 100% with hold < shed.
      # lorenzolfm/garimpo#571 measures I/O pressure where CI runs instead.
      ioStallPercent = {
        hold = 99;
        shed = 100;
      };
    };

    # What stops every job. GPU use says nothing here: the compositor alone can
    # pass the module's 15% limit, and the terminal counts as a client.
    availabilityGate = {
      # Below the limits in `pressure`, for when one job at a time is too slow.
      minAvailableMemoryGiB = 4;
      maxRootDiskPercent = 90;
      conflictUnits = ["borgmatic.service"];
      vetoProcesses = {
        exact = ["obs"];
        # The brackets keep a pattern from matching its own text. The worker
        # runs several gates at once, and each would take the pgrep of another
        # for a game.
        pattern = ["SteamLaunch [A]ppId=" "[p]csx2" "[d]uckstation"];
      };
    };
  };

  # Hyprland doesn't tell logind when it is idle, and without that the desktop
  # always counts as in use. swayidle tells it, and takes it back on the first
  # input, when it starts and when it stops. GNOME sets the hint itself.
  #
  # A switch doesn't start new units of graphical-session.target, which refuses
  # manual starts. default.target brings swayidle into a session already running.
  systemd.user.services.swayidle = lib.mkIf cfg.enable {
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
}
