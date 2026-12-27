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
  # contabo-host is the VPS's public address, which stops accepting SSH
  # (lorenzolfm/homelab#2342). It stays as borg's name for the repository, for
  # the same reason as above, and ssh dials the tailnet name instead.
  contaboAddress = "vps.tail174781.ts.net";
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

  # borg splits BORG_RSH with Python's shlex.split (POSIX mode), so every token
  # joined with spaces must be non-empty and free of whitespace, quotes, and
  # backslashes to round-trip 1-to-1 as a single ssh argument.
  isShlexToken = value:
    builtins.isString value && builtins.match "[^[:space:]\"'\\\\]+" value != null;

  # OpenSSH records port-22 hosts bare and non-22 hosts as [host]:port in
  # known_hosts. Deriving HostKeyAlias from (host, port) keeps it in sync with
  # the repository URL and avoids [host]:22 mismatches on the default port.
  knownHostKeyFor = host: port:
    assert lib.assertMsg (isShlexToken host) "backup: host must be a single non-empty token";
    assert lib.assertMsg (!lib.hasInfix "[" host) "backup: host must not contain '['";
    assert lib.assertMsg (!lib.hasInfix "]" host) "backup: host must not contain ']'";
    assert lib.assertMsg (builtins.isInt port) "backup: port must be an integer";
    assert lib.assertMsg (port >= 1 && port <= 65535) "backup: port must be in 1..65535";
      if port == 22
      then host
      else "[${host}]:${toString port}";

  sshCommandFor = {
    destination,
    host,
    port,
    address ? null,
  }:
    assert lib.assertMsg (isShlexToken destination) "backup: destination must be a single non-empty token";
    assert lib.assertMsg (address == null || builtins.isString address) "backup: address must be null or a string";
    assert lib.assertMsg (address == null || address != "") "backup: address must be null when omitted, not empty";
    assert lib.assertMsg (address == null || builtins.match "[A-Za-z0-9._:-]+" address != null) "backup: address contains invalid characters";
    assert lib.assertMsg (address == null || !lib.hasPrefix "-" address) "backup: address must not start with '-'";
    assert lib.assertMsg (address == null || address != host) "backup: address must differ from host";
    let
      # Always pair HostName with HostKeyAlias so ssh keeps verifying the
      # existing host key for (host, port) instead of TOFU-accepting a new
      # key under the dialed address.
      args =
        [
          "ssh"
          "-o"
          "StrictHostKeyChecking=accept-new"
        ]
        ++ lib.optionals (address != null) [
          "-o"
          "HostName=${address}"
          "-o"
          "HostKeyAlias=${knownHostKeyFor host port}"
        ]
        ++ [
          "-i"
          config.sops.secrets."borg-ssh-key-${destination}".path
        ];
    in
      assert lib.assertMsg (builtins.all isShlexToken args) "backup: ssh_command contains a token that shlex.split would split";
        lib.concatStringsSep " " args;

  uptimeKumaHookFor = destination: {
    uptime_kuma.push_url = config.sops.placeholder."uptime-kuma-push-${destination}";
  };

  mkConfig = {
    sourceDirectories,
    repoPath,
    host,
    address ? null,
    port ? 22,
    destination,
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
      repositories =
        assert lib.assertMsg (isShlexToken host) "backup: host must be a single non-empty token";
        assert lib.assertMsg (builtins.isInt port) "backup: port must be an integer";
        assert lib.assertMsg (port >= 1 && port <= 65535) "backup: port must be in 1..65535"; [
          {
            path = "ssh://borg@${host}:${toString port}${repoPath}";
            label = "${baseNameOf repoPath}-${destination}";
          }
        ];
      encryption_passcommand = passphraseCommand;
      ssh_command = sshCommandFor {
        inherit destination host port address;
      };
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
        address = homelab2Address;
        port = homelab2Port;
        destination = "homelab2";
      };
      hot-contabo = mkConfig {
        sourceDirectories = hotSourceDirectories;
        repoPath = hotRepoPathContabo;
        host = contaboHost;
        address = contaboAddress;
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
