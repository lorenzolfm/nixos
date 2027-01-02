# Pitaco's runner: it takes the loops and tasks of pitaco on the homelab and
# runs each in a Docker container here, with Codex on Lorenzo's ChatGPT plan and
# agy on his Google one.
# The desktop has the memory for it, and pitaco cannot start jobs in Kubernetes
# yet (lorenzolfm/pitaco#358).
#
# It stays off until `sudo pitaco-runner-setup` has stored a runner token, which
# an owner makes in pitaco, and signed in to both. Those logins are the runner's
# own: two copies of one login sign each other out when they refresh it. A lost
# one only takes its agent off the offer.
#
# This repository is public and pitaco is not, so its package is no flake input:
# CI could not fetch it. `pitaco-runner-update` gets the program and the job
# image of pitaco's main branch from Garimpo's cache, at boot and every night,
# and adds the Codex and agy of this configuration to the image.
{
  config,
  lib,
  llm-agents,
  pkgs,
  ...
}: let
  user = "pitaco-runner";
  # Holds the token, both logins and the job folders.
  stateDir = "/var/lib/${user}";
  # Links to the program in use, written by the update as lorenzo, whose GitHub
  # login reads the repository.
  programDir = "/var/lib/${user}-program";
  image = "pitaco-agent:current";

  inherit (llm-agents.packages.${pkgs.stdenv.hostPlatform.system}) antigravity-cli codex;
  docker = config.virtualisation.docker.package;

  setup = pkgs.writeShellApplication {
    name = "pitaco-runner-setup";
    runtimeInputs = [pkgs.coreutils pkgs.systemd pkgs.util-linux antigravity-cli codex];
    text = ''
      if [ "$(id -u)" -ne 0 ]; then
        echo "run it with sudo" >&2
        exit 1
      fi
      install --directory --owner=${user} --group=${user} --mode=0700 ${stateDir} ${stateDir}/.codex ${stateDir}/.gemini

      if [ ! -s ${stateDir}/token ] || [ "''${1:-}" = --new-token ]; then
        read -r -s -p "Runner token from pitaco (it stays hidden): " token
        echo
        if [ -z "$token" ]; then
          echo "no token given" >&2
          exit 1
        fi
        (umask 077 && printf '%s' "$token" > ${stateDir}/token.new)
        mv ${stateDir}/token.new ${stateDir}/token
      fi

      as_runner=(setpriv --reuid=${user} --regid=${user} --clear-groups env --ignore-environment "HOME=${stateDir}" "PATH=$PATH")
      cd ${stateDir}
      if ! "''${as_runner[@]}" codex login status; then
        "''${as_runner[@]}" codex login
      fi
      # Its browser may be on another computer, so it takes a code back.
      if ! "''${as_runner[@]}" agy login --status; then
        "''${as_runner[@]}" agy login --no-browser
      fi
      echo "Getting the newest runner and job image. This can take a few minutes."
      systemctl start pitaco-runner-update.service
      systemctl restart pitaco-runner.service
      echo "The runner is on. Follow it with: journalctl -fu pitaco-runner"
    '';
  };

  update = pkgs.writeShellApplication {
    name = "pitaco-runner-update";
    runtimeInputs = [config.nix.package pkgs.coreutils pkgs.git pkgs.gnutar docker];
    text = ''
      # Through git, which signs in with gh: Nix has no token here.
      flake='git+https://github.com/lorenzolfm/pitaco?ref=main&shallow=1'
      get() {
        nix build --refresh --max-jobs "$1" --no-link --print-out-paths "$flake#$2"
      }
      # No build here: it takes most of the machine. Without a cached program
      # the version in use stays.
      program="$(get 0 pitaco)"
      # CI caches what is in the image, not always the image. Packing it is quick.
      base="$(get 1 agentBaseImage)"

      # Links, not copies: Codex finds the helper that runs its commands next to
      # its real path. The word in front changes with this recipe.
      version="links $base ${codex} ${antigravity-cli}"
      if ! docker image inspect ${image} >/dev/null 2>&1 ||
        [ "$(cat ${programDir}/image-version 2>/dev/null)" != "$version" ]; then
        docker load --quiet --input "$base"
        context="$(mktemp --directory)"
        trap 'rm --recursive --force "$context"' EXIT
        mkdir "$context/bin"
        ln --symbolic ${lib.getExe codex} "$context/bin/codex"
        ln --symbolic ${lib.getExe antigravity-cli} "$context/bin/agy"
        printf '%s\n' 'FROM pitaco-agent-base:local' 'COPY nix/store /nix/store' 'COPY bin /bin/' \
          > "$context/Dockerfile"
        mapfile -t closure < <(nix path-info --recursive ${codex} ${antigravity-cli})
        tar --create --directory "$context" Dockerfile bin \
          --directory / "''${closure[@]#/}" |
          docker build --quiet --tag ${image} -
        printf '%s\n' "$version" > ${programDir}/image-version
      fi

      # These links also keep both from Nix's garbage collection.
      nix build --out-link ${programDir}/program "$program"
      nix build --out-link ${programDir}/base "$base"
    '';
  };

  # A stopped runner gives its jobs back to the queue, and a job that loses its
  # runner three times fails. So restart only for a new version, with no job.
  restartWhenIdle = pkgs.writeShellApplication {
    name = "pitaco-runner-restart-when-idle";
    runtimeInputs = [pkgs.coreutils pkgs.findutils pkgs.systemd];
    text = ''
      systemctl is-active --quiet pitaco-runner.service || {
        systemctl start pitaco-runner.service
        exit 0
      }
      pid="$(systemctl show --property=MainPID --value pitaco-runner.service)"
      if [ "$(readlink "/proc/$pid/exe")" = "$(readlink --canonicalize ${programDir}/program/bin/pitaco)" ]; then
        exit 0
      fi
      if [ -n "$(find ${stateDir}/jobs -mindepth 2 -maxdepth 2 -name 'job-*' -print -quit)" ]; then
        echo "a job is running: the new version waits for the next update"
        exit 0
      fi
      systemctl restart pitaco-runner.service
    '';
  };

  start = pkgs.writeShellApplication {
    name = "pitaco-runner-start";
    text = ''
      RUNNER_TOKEN="$(< "$CREDENTIALS_DIRECTORY/token")"
      export RUNNER_TOKEN
      exec ${programDir}/program/bin/pitaco runner
    '';
  };
in {
  environment.systemPackages = [setup];

  users.users.${user} = {
    isSystemUser = true;
    group = user;
    home = stateDir;
    extraGroups = ["docker"];
  };
  users.groups.${user} = {};

  systemd = {
    services = {
      pitaco-runner = {
        description = "Pitaco runner";
        wantedBy = ["multi-user.target"];
        wants = ["network-online.target"];
        requires = ["docker.service"];
        after = ["network-online.target" "docker.service" "tailscaled.service"];
        # A rebuild must not stop a job: the update restarts it when idle.
        restartIfChanged = false;
        unitConfig.ConditionPathExists = [
          "${stateDir}/token"
          "${stateDir}/.codex/auth.json"
          "${programDir}/program"
        ];
        path = [docker pkgs.git];
        environment = {
          # Plain HTTP, but only inside the tailnet, which encrypts it.
          RUNNER_URL = "http://pitaco-runner.tail174781.ts.net:50055";
          RUNNER_ALLOW_INSECURE_HTTP = "true";
          PITACO_FORGE_URL = "https://pitaco.tail174781.ts.net/rpc";
          RUNNER_DIR = "${stateDir}/jobs";
          RUNNER_ENGINE = "docker";
          RUNNER_BASE_IMAGE = image;
          RUNNER_LABELS = "desktop";
          RUNNER_SLOTS = "2";
          RUNNER_AGENTS = "codex,agy";
          # Writable, so a refreshed login is kept.
          RUNNER_AUTH_MOUNTS = lib.concatMapStringsSep "," (dir: "${stateDir}/${dir}:/home/agent/${dir}:rw") [
            ".codex"
            ".gemini"
          ];
        };
        # No PrivateTmp: Docker mounts the runner's sockets from /tmp.
        serviceConfig = {
          ExecStart = lib.getExe start;
          LoadCredential = "token:${stateDir}/token";
          User = user;
          Group = user;
          StateDirectory = user;
          StateDirectoryMode = "0700";
          Restart = "always";
          RestartSec = 30;
          NoNewPrivileges = true;
          ProtectSystem = "strict";
          ReadWritePaths = ["/tmp"];
          ProtectHome = true;
        };
      };

      pitaco-runner-update = {
        description = "Get the newest Pitaco runner and job image";
        wants = ["network-online.target"];
        requires = ["docker.service"];
        after = ["network-online.target" "docker.service" "tailscaled.service"];
        restartIfChanged = false;
        serviceConfig = {
          Type = "oneshot";
          ExecStart = lib.getExe update;
          # Root: starting a unit needs it.
          ExecStartPost = "+${lib.getExe restartWhenIdle}";
          User = "lorenzo";
          StateDirectory = "${user}-program";
          TimeoutStartSec = "30m";
        };
      };
    };

    # Docker cannot start a job when a folder it mounts is missing.
    tmpfiles.rules = ["d ${stateDir}/.gemini 0700 ${user} ${user} -"];

    timers.pitaco-runner-update = {
      description = "Get the newest Pitaco runner and job image every night";
      wantedBy = ["timers.target"];
      timerConfig = {
        OnBootSec = "3m";
        OnActiveSec = "1m";
        OnCalendar = "04:40";
      };
    };
  };
}
