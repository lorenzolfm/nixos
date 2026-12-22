# Drive the real module, session and swayidle with real key presses. Only the
# worker is a stand-in, so this needs neither Garimpo nor a pairing token.
{
  pkgs,
  garimpo,
}: let
  inherit (pkgs) lib;

  # Reports what a job would see, then waits for SIGTERM like the real worker.
  worker = pkgs.writeShellApplication {
    name = "garimpo-worker";
    text = ''
      trap 'echo released >> events; exit 0' TERM
      printf '%s\n' "$@" > arguments
      cat "$CREDENTIALS_DIRECTORY/token" > token
      env -i HOME="$PWD" PATH="$PATH" NIX_REMOTE=daemon \
        nix-build --no-out-link ${probe} > built
      echo leasing >> events
      while true; do sleep 0.1; done
    '';
  };

  probe = pkgs.writeText "garimpo-probe.nix" ''
    derivation {
      name = "garimpo-probe";
      system = builtins.currentSystem;
      builder = "/bin/sh";
      args = ["-c" "echo $NIX_BUILD_CORES > $out"];
    }
  '';

  # Stands in for UWSM, which starts graphical-session.target the same way.
  session = pkgs.writeShellScript "session" ''
    export XDG_CURRENT_DESKTOP=Hyprland
    systemctl --user import-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP
    systemctl --user start test-session.target
    exec ${lib.getExe pkgs.xterm}
  '';
in
  pkgs.testers.runNixOSTest {
    name = "desktop-garimpo";
    requiredFeatures.kvm = false;

    node.specialArgs.garimpo = {
      inherit (garimpo) nixosModules;
      packages.x86_64-linux.garimpo-worker = worker;
    };

    nodes.machine = {
      imports = [./garimpo.nix];
      options.sops.secrets = lib.mkOption {
        type = lib.types.attrsOf lib.types.anything;
        default = {};
      };

      config = {
        virtualisation = {
          writableStore = true;
          additionalPaths = [probe];
          memorySize = 2048;
          # Cage does not start on the default graphics card.
          qemu.options = ["-vga none -device virtio-gpu-pci"];
        };
        nix.settings.substituters = lib.mkForce [];
        networking.nftables.enable = true;
        environment.systemPackages = [pkgs.netcat];
        environment.etc."pairing-token".text = "test-token";

        # The idle rule is off on the desktop; this test covers it when it is on.
        garimpo.desktop.requireIdle = true;
        services.garimpo-worker = {
          enable = lib.mkForce true;
          tokenFile = lib.mkForce "/etc/pairing-token";
          availabilityGate.minAvailableMemoryGiB = lib.mkForce 1;
        };

        users.users.lorenzo = {
          isNormalUser = true;
          uid = 1000;
        };
        services.cage = {
          enable = true;
          user = "lorenzo";
          program = session;
        };
        systemd.user = {
          targets.test-session = {
            bindsTo = ["graphical-session.target"];
            before = ["graphical-session.target"];
          };
          services.swayidle.serviceConfig.ExecStart =
            lib.mkForce "${lib.getExe pkgs.swayidle} -w idlehint 20";
        };
      };
    };

    testScript = ''
      state = "/var/lib/garimpo-worker"
      hint = "loginctl list-sessions --json=short | ${lib.getExe pkgs.jq} -e '.[] | select(.seat == \"seat0\") | .idle"
      start = "systemctl start garimpo-worker.service"

      def last_event(event: str) -> str:
          return f"test \"$(tail -n1 {state}/events)\" = {event}"

      machine.wait_until_succeeds("systemctl --user -M lorenzo@ is-active swayidle.service")

      with subtest("A switch starts swayidle in a session already running"):
          user = "systemctl --user -M lorenzo@"
          machine.succeed(f"{user} stop swayidle.service")
          # What switch-to-configuration does with each active target.
          machine.succeed(f"{user} start default.target")
          machine.wait_until_succeeds(f"{user} is-active swayidle.service", timeout=60)

      with subtest("Nothing runs while the desktop is in use"):
          machine.send_key("a")
          machine.wait_until_succeeds(f"{hint} | not'")
          machine.send_key("a")
          machine.succeed(start)
          # The gate is checked in the wrapper, which ends the start without launching the worker.
          machine.wait_until_fails("systemctl is-active garimpo-worker.service", timeout=30)
          machine.fail("test -e /var/lib/garimpo-worker/events")
          machine.fail("garimpo-worker-ctl check")

      with subtest("An idle desktop takes jobs"):
          machine.wait_until_succeeds(f"{hint}'")
          machine.succeed(start)
          machine.wait_until_succeeds(last_event("leasing"))
          arguments = machine.succeed(f"cat {state}/arguments").splitlines()
          assert not any(argument.startswith("--gate") for argument in arguments), arguments
          assert "--hysteresis-secs" not in arguments, arguments
          for flag, value in [
              ("--name", "desktop"),
              ("--label", "desktop"),
              ("--label", "x86_64-linux"),
              ("--label", "big"),
              ("--max-concurrency", "4"),
          ]:
              assert (flag, value) in zip(arguments, arguments[1:]), (flag, value, arguments)
          assert machine.succeed(f"cat {state}/token").strip() == "test-token"

      with subtest("Its builds get four cores, other users' builds do not"):
          assert machine.succeed(f"cat $(cat {state}/built)").strip() == "4"
          machine.succeed("! grep -qx 'cores = 4' /etc/nix/nix.conf")

      with subtest("Using the desktop stops it within a minute and releases its jobs"):
          machine.send_key("a")
          machine.wait_until_succeeds(last_event("released"), timeout=60)
          machine.wait_until_fails("systemctl is-active garimpo-worker.service", timeout=60)
          machine.fail("systemctl is-failed garimpo-worker.service")

      with subtest("It resumes by itself once the desktop is idle"):
          machine.wait_until_succeeds(last_event("leasing"), timeout=600)

      with subtest("A game stops it even without input"):
          machine.execute("bash -c 'sleep 600; true' reaper SteamLaunch AppId=1 >&2 &")
          machine.wait_until_succeeds(last_event("released"), timeout=60)

      with subtest("It only reaches Garimpo over the tailnet"):
          connect = "nc -z -w 5 10.0.2.2 50051"
          machine.fail(f"su -s /bin/sh garimpo-worker -c '{connect}'")
          rules = machine.succeed("nft list table inet garimpo-worker")
          assert "packets 0 " not in rules, rules

      with subtest("Nobody logged in at the screen counts as idle"):
          machine.succeed("pkill -f '[A]ppId=1'")
          machine.systemctl("stop cage-tty1.service")
          machine.wait_until_fails(f"{hint} != null'")
          machine.wait_until_succeeds("garimpo-worker-ctl check")
    '';
  }
