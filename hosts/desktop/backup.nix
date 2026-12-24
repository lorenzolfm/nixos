{
  config,
  lib,
  pkgs,
  ...
}: let
  settingsFormat = pkgs.formats.yaml {};

  # The name is only borg's identity for the repository: a new URL makes borg
  # refuse a "relocated" repository. ssh dials the address instead, because
  # avahi's mdns4_minimal answers for .local before DNS does, so lab.local
  # rarely resolves. That failed every backup from 2026-12-02 on.
  # 10.0.1.2 is Envoy's LAN address (infra/network in lorenzolfm/homelab).
  homelab2Host = "lab.local";
  homelab2Address = "10.0.1.2";
  homelab2Port = 2222;
  hotRepoPathHomelab2 = "/data/repo/hot";

  # The contabo hostname and the uptime-kuma push URLs live in secrets.yaml,
  # not in local-secrets/: flake evaluation is pure (nixos-rebuild and CI
  # alike), and under pure eval `builtins.pathExists` on an out-of-tree path
  # returns false even when the file exists, so a pathExists fallback would
  # silently deploy a broken config. Instead the borgmatic YAML references
  # sops placeholders and is rendered with the real values at activation.
  contaboHost = config.sops.placeholder."contabo-host";
  contaboPort = 22;
  hotRepoPathContabo = "/srv/borg/lorenzo-desktop/hot";

  hotSourceDirectories = [
    "/home/lorenzo/.ssh"
    "/home/lorenzo/.gnupg"
    "/home/lorenzo/.sparrow"
    "/home/lorenzo/.claude"
    "/home/lorenzo/Documents"
    "/home/lorenzo/Desktop"
    "/home/lorenzo/Downloads"
  ];

  passphraseCommand = "cat ${config.sops.secrets."borg-passphrase".path}";
  sshCommandFor = destination: sshOptions:
    lib.concatStringsSep " " (
      ["ssh" "-o StrictHostKeyChecking=accept-new"]
      ++ sshOptions
      ++ ["-i ${config.sops.secrets."borg-ssh-key-${destination}".path}"]
    );

  uptimeKumaHookFor = destination: {
    uptime_kuma.push_url = config.sops.placeholder."uptime-kuma-push-${destination}";
  };

  mkConfig = {
    sourceDirectories,
    repoPath,
    host,
    port ? 22,
    destination,
    sshOptions ? [],
    retention ? {
      keep_daily = 7;
      keep_weekly = 4;
      keep_monthly = 6;
    },
    compression ? "auto,zstd",
    skipActions ? [],
    checks ? [
      {
        name = "repository";
        frequency = "2 weeks";
      }
      {
        name = "archives";
        frequency = "1 month";
      }
    ],
  }:
    {
      source_directories = sourceDirectories;
      repositories = [
        {
          path = "ssh://borg@${host}:${toString port}${repoPath}";
          label = "${baseNameOf repoPath}-${destination}";
        }
      ];
      encryption_passcommand = passphraseCommand;
      ssh_command = sshCommandFor destination sshOptions;
      inherit compression checks;
    }
    // retention
    // uptimeKumaHookFor destination
    // (
      if skipActions == []
      then {}
      else {skip_actions = skipActions;}
    );
in {
  sops = {
    age = {
      keyFile = "/var/lib/sops-nix/key.txt";
      generateKey = true;
      sshKeyPaths = [];
    };

    defaultSopsFile = ./secrets.yaml;
    secrets = {
      "borg-passphrase" = {};
      "borg-ssh-key-homelab2" = {
        mode = "0400";
      };
      "borg-ssh-key-contabo" = {
        mode = "0400";
      };
      "contabo-host" = {};
      "uptime-kuma-push-homelab2" = {};
      "uptime-kuma-push-contabo" = {};
    };

    # Render every borgmatic config through sops so the placeholders above are
    # substituted at activation, then point /etc/borgmatic.d/<name>.yaml at the
    # rendered file instead of the placeholder-bearing store copy. The module's
    # build-time `borgmatic config validate` still runs on the store copy.
    templates =
      lib.mapAttrs' (
        name: cfg:
          lib.nameValuePair "borgmatic-${name}.yaml" {
            file = settingsFormat.generate "${name}.yaml" cfg;
          }
      )
      config.services.borgmatic.configurations;
  };
  environment.etc =
    lib.mapAttrs' (
      name: _:
        lib.nameValuePair "borgmatic.d/${name}.yaml" {
          source = lib.mkForce config.sops.templates."borgmatic-${name}.yaml".path;
        }
    )
    config.services.borgmatic.configurations;

  services.borgmatic = {
    enable = true;
    configurations = {
      hot-homelab2 = mkConfig {
        sourceDirectories = hotSourceDirectories;
        repoPath = hotRepoPathHomelab2;
        host = homelab2Host;
        port = homelab2Port;
        destination = "homelab2";
        # The alias keeps the host key that is already in known_hosts.
        sshOptions = [
          "-o HostName=${homelab2Address}"
          "-o HostKeyAlias=[${homelab2Host}]:${toString homelab2Port}"
        ];
      };
      hot-contabo = mkConfig {
        sourceDirectories = hotSourceDirectories;
        repoPath = hotRepoPathContabo;
        host = contaboHost;
        port = contaboPort;
        destination = "contabo";
        skipActions = [
          "compact"
          "check"
        ];
      };
    };
  };

  systemd.timers.borgmatic.enable = true;
}
