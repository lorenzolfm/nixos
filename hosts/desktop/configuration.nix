{
  lib,
  pkgs,
  ...
}: {
  imports = [
    ../common/configuration.nix
    ../common/colab-llm.nix
    ./hardware-configuration.nix
    ./backup.nix
    ./disk-cleanup.nix
    ./garimpo.nix
    ./oom.nix
    ./pitaco-runner.nix
    ./rebuild-drift.nix
    ./lune-boot.nix
    ./secure-boot.nix
    ./scb-repo.nix
    ./numes.nix
    ./rgb.nix
    ./signal.nix
    ./stitch.nix
    ./gaming.nix
    ./work-mac-ci.nix
  ];

  nixpkgs.overlays = [
    # gh asks the keyring before it reads the login in ~/.config/gh/hosts.yml.
    # Until someone logs in the keyring is locked and can't show its prompt, so
    # gh would hang, and with it the ships that lune-boot.nix starts.
    (_: prev: {
      gh = prev.symlinkJoin {
        inherit (prev.gh) name meta;
        paths = [prev.gh];
        nativeBuildInputs = [prev.makeWrapper];
        postBuild = "wrapProgram $out/bin/gh --set DBUS_SESSION_BUS_ADDRESS disabled:";
      };
    })
    (_final: prev: {
      librepods = prev.librepods.overrideAttrs (old: {
        patches =
          (old.patches or [])
          ++ [
            ../../pkgs/librepods/0001-match-sinks-by-mac-not-name.patch
            ../../pkgs/librepods/0002-guard-null-sink-info.patch
            ../../pkgs/librepods/0003-pause-on-ear-removal-without-tearing-down-sink.patch
            ../../pkgs/librepods/0004-read-mpris-properties-without-introspection.patch
          ];
        # The patches are rooted at the repo, but sourceRoot is source/linux.
        patchFlags = ["-p2"];
      });
    })
  ];

  boot = {
    loader = {
      systemd-boot = {
        enable = true;
        configurationLimit = 5;
        # The boot menu's editor can start a root shell (init=/bin/sh). That is
        # past the disk's encryption once the TPM unlocks it.
        editor = false;
      };
      efi.canTouchEfiVariables = true;
    };

    # Let the TPM unlock the root disk, so the desktop comes back by itself
    # after a power cut. It does nothing until the TPM is enrolled by hand
    # (systemd-cryptenroll), and boot asks for the passphrase whenever the TPM
    # can't unlock.
    initrd.luks.devices."luks-1bf36c22-8c79-4346-893b-4c73873f9136".crypttabExtraOpts = ["tpm2-device=auto"];

    # /tmp lives on the root disk, and systemd only ages it out after 10 days;
    # nix-shell and Claude Code temp dirs piled up to 111G inside that window.
    tmp.cleanOnBoot = true;

    kernel.sysctl."kernel.perf_event_paranoid" = 1;
    kernel.sysctl."kernel.kptr_restrict" = 0;
  };

  nix.gc = {
    automatic = true;
    dates = "weekly";
    options = "--delete-older-than 14d";
  };
  nix.settings.auto-optimise-store = true;

  zramSwap.enable = true;

  networking = {
    hostName = "nixos";
    extraHosts = ''
      10.0.1.1 homelab.local
      10.0.1.9 homelab-1.local
      10.0.1.4 homelab-2.local
    '';
    networkmanager.enable = true;
    nftables.enable = true;
    firewall = {
      enable = true;
      logReversePathDrops = true;
      logRefusedConnections = true;
      interfaces = {
        tailscale0 = {
          allowedTCPPorts = [
            22
            7473
          ];
        };
        "br-*" = {
          allowedTCPPorts = [8000];
        };
      };
    };
  };

  time.timeZone = "America/Sao_Paulo";
  i18n.defaultLocale = "en_US.UTF-8";

  i18n.extraLocaleSettings = {
    LC_ADDRESS = "en_US.UTF-8";
    LC_IDENTIFICATION = "en_US.UTF-8";
    LC_MEASUREMENT = "en_US.UTF-8";
    LC_MONETARY = "en_US.UTF-8";
    LC_NAME = "en_US.UTF-8";
    LC_NUMERIC = "en_US.UTF-8";
    LC_PAPER = "en_US.UTF-8";
    LC_TELEPHONE = "en_US.UTF-8";
    LC_TIME = "en_US.UTF-8";
  };

  security.rtkit.enable = true;

  services = {
    earlyoom = {
      enable = true;
      freeMemThreshold = 5;
      freeSwapThreshold = 10;
      extraArgs = [
        "--avoid"
        "(^systemd|Hyprland|gnome-shell|gnome-keyring|^gdm|pipewire|wireplumber|dbus-broker|dconf|xdg-|at-spi|gvfsd|swaync|waybar|^luned$|^lune-mux$|portal|sshd|tailscaled|NetworkManager)"
        "--prefer"
        "rust-analyzer"
      ];
    };

    xserver = {
      enable = true;
      xkb = {
        layout = "us";
        variant = "";
      };
      videoDrivers = ["nvidia"];
    };
    displayManager.gdm = {
      enable = true;
      # Background jobs run here with nobody logged in at the screen, so the
      # login screen must not suspend the machine on idle; manual suspend
      # stays enabled.
      autoSuspend = false;
    };
    displayManager.defaultSession = "hyprland-uwsm";
    desktopManager.gnome.enable = true;
    # GNOME turns on the Orca screen reader by default; it isn't used here.
    orca.enable = false;

    printing.enable = true;

    pulseaudio.enable = false;
    pipewire = {
      enable = true;
      alsa.enable = true;
      alsa.support32Bit = true;
      pulse.enable = true;
      # The AirPods' own play/pause button sends an AVRCP passthrough command,
      # which only reaches the desktop if something registers a player with
      # bluez and forwards to MPRIS. Two things can register one and only one
      # may, or the registration is refused and the button does nothing.
      #
      # WirePlumber's dummy player registers but forwards nothing, so it is
      # explicitly off; mpris-proxy below does the forwarding and is what
      # actually makes the button work. Verified by testing both in isolation.
      wireplumber.extraConfig."51-bluez-avrcp" = {
        "monitor.bluez.properties" = {
          "bluez5.dummy-avrcp-player" = false;
        };
      };
    };

    # sshd is reachable only over the tailnet (see networking.firewall above)
    # and from the wired LAN (see networking.firewall.extraInputRules below).
    # openFirewall is off because its default would open port 22 on every
    # interface. Keys-only on top of that means being on either network is
    # not enough to log in. The physical console stays available if a key is
    # ever lost.
    openssh.openFirewall = false;
    openssh.settings = {
      PasswordAuthentication = false;
      KbdInteractiveAuthentication = false;
    };

    # Publishes the box as nixos.local so LAN clients can reach it by name.
    # openFirewall is off for the same reason as sshd; the wired-LAN rule
    # below lets mDNS in. IPv6 is off so nixos.local publishes only its IPv4
    # address, matching the IPv4-only firewall and fail2ban rules.
    avahi = {
      enable = true;
      openFirewall = false;
      ipv6 = false;
      nssmdns4 = true;
      settings.publish = {
        disable-publishing = false;
        publish-addresses = true;
        publish-aaaa-on-ipv4 = false;
      };
    };

    fail2ban = {
      enable = true;
      # Never ban trusted networks: loopback, LAN, and the Tailscale
      # CGNAT range (100.64.0.0/10) so my notebook over Tailscale is exempt.
      ignoreIP = [
        "127.0.0.1/8"
        "10.0.0.0/8"
        "100.64.0.0/10"
      ];
    };
    blueman.enable = true;
  };

  # Bridges AVRCP passthrough from the AirPods to MPRIS, so the button on the
  # headphones pauses whatever is playing. bluez ships the unit; asDropin
  # enables it without redefining it (a full definition would collide with
  # the unit bluez already installs at the same path).
  systemd.user.services.mpris-proxy = {
    overrideStrategy = "asDropin";
    wantedBy = ["default.target"];
  };

  # Wired LAN access: sshd and mDNS, only on the onboard NIC and only from
  # the 10.0.0.0/8 LAN (the same range fail2ban trusts above).
  networking.firewall.extraInputRules = ''
    iifname "enp7s0" ip saddr 10.0.0.0/8 tcp dport 22 accept comment "ssh from the wired LAN"
    iifname "enp7s0" ip saddr 10.0.0.0/8 udp dport 5353 accept comment "mDNS from the wired LAN"
  '';

  users.users.lorenzo = {
    isNormalUser = true;
    description = "Lorenzo";
    openssh.authorizedKeys.keys = [
      "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAID/67UYdIgV7PwpayA/4Ogc7u84q8FQ5AKrLLRX7q3zT lorenzo@lorenzo-mac"
      "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIC2msniVULYTITZN4q2LXHkN4AZV97ttv6hW507wuWB6 lorenzo@iphone-termius"
      "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDpDOjBNL1Xy1VTmKQ5prOuXqEVFBBAQYzmw09D7CUby lorenzo@work-macbook"
    ];
    extraGroups = [
      "networkmanager"
      "wheel"
      "docker"
      "dialout"
    ];
    packages = with pkgs; [
      cliphist
      fd
      file
      fzf
      grim
      pavucontrol
      pinentry-tty
      poppler
      slurp
      sparrow
      swappy
      vlc
      wbg
      wl-clipboard
      yazi
    ];
  };

  environment = {
    sessionVariables = {
      # Qt defaults to the xcb platform plugin and aborts under Hyprland, where
      # there is no X display. Prefer wayland, keeping xcb as fallback for Qt
      # apps built without the wayland plugin.
      QT_QPA_PLATFORM = "wayland;xcb";

      # GTK 4.22 defaults to the Vulkan renderer, which here enumerates only the AMD
      # iGPU (card1) and never the NVIDIA card driving both monitors. GTK renders on
      # a GPU wired to no display and hands Hyprland a buffer it cannot sample, so
      # every GTK4 app (Files, gnome-text-editor) maps a solid black window. Use the
      # GL renderer instead.
      GSK_RENDERER = "ngl";

      # Propagate sccache to systemd user sessions and GUI-launched
      # editors/toolchains that do not source /etc/profile.
      RUSTC_WRAPPER = "/run/current-system/sw/bin/sccache";
    };

    systemPackages = with pkgs; [
      (appimage-run.override {
        extraPkgs = pkgs: [pkgs.libxshmfence];
      })
      bitcoin
      boost
      cmake
      docker
      gcc
      gws
      heaptrack
      hyperfine
      libevent
      libnotify
      librepods
      libsystemtap
      obs-studio
      pamixer
      perf
      pkgconf
      playerctl
      protols
      python314
      qrencode
      rofi
      signal-desktop
      spotify
      sqlite
      ssss
      swaynotificationcenter
      telegram-desktop
      terraform
      trezor-suite
      vicinae
      waybar
      zbar
      zmqpp
    ];
  };

  virtualisation.docker.enable = true;
  users.defaultUserShell = pkgs.fish;

  programs = {
    git = {
      enable = true;
      config = {
        user = {
          signingKey = "/home/lorenzo/.ssh/id_ed25519.pub";
          email = "maturanolorenzo@gmail.com";
          name = "Lorenzo";
        };
        gpg = {
          format = "ssh";
          ssh = {
            allowedSignersFile = "/home/lorenzo/.ssh/allowed-signers";
          };
        };
        commit = {
          gpgSign = true;
        };
        hook.strip-ai-attribution = {
          event = ["prepare-commit-msg" "commit-msg"];
          command = lib.getExe (pkgs.callPackage ../../pkgs/strip-ai-attribution {});
        };
      };
    };

    ssh.extraConfig = ''
      Host mac
        HostName macbook.tail174781.ts.net
        User lorenzo
        IdentityFile ~/.ssh/id_ed25519
    '';

    hyprland = {
      enable = true;
      xwayland.enable = true;
      # Without UWSM nothing activates graphical-session.target, so
      # xdg-desktop-portal (Requisite=graphical-session.target) can never
      # start: no portals, and GTK apps ignore the dark color-scheme.
      withUWSM = true;
      portalPackage = pkgs.xdg-desktop-portal-hyprland;
    };
  };

  hardware = {
    enableAllFirmware = true;

    graphics.enable = true;

    nvidia = {
      modesetting.enable = true;
      open = false;
      nvidiaSettings = true;
    };

    bluetooth = {
      enable = true;
      powerOnBoot = true;
      settings = {
        General = {
          Experimental = true;
          FastConnectable = true;
          Class = "0x000100";
          DiscoverableTimeout = 0;
          PairableTimeout = 0;
        };
        Policy = {
          AutoEnable = true;
          ReconnectAttempts = 0;
        };
      };
    };
  };

  xdg.portal = {
    enable = true;
    extraPortals = [pkgs.xdg-desktop-portal-gtk];
    xdgOpenUsePortal = true;
  };

  system.stateVersion = "24.11";
}
