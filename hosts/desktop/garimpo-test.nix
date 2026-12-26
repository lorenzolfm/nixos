# Drive the real worker, module, session and swayidle with real Nix builds and
# real key presses. Only the server is a stand-in, the one Garimpo tests with, so
# this needs no pairing token. Two VMs, so that they can run at the same time.
{
  pkgs,
  garimpo,
}: let
  inherit (pkgs) lib;

  python = pkgs.python3.withPackages (packages: [packages.grpcio packages.protobuf]);

  protobufs =
    pkgs.runCommand "garimpo-protobufs" {
      nativeBuildInputs = [(pkgs.python3.withPackages (packages: [packages.grpcio-tools]))];
    } ''
      mkdir "$out"
      cd ${garimpo}/proto
      python3 -m grpc_tools.protoc -I . --python_out="$out" garimpo/v1/*.proto
    '';

  # It listens on loopback only. Here it answers from another network namespace.
  controlPlane = pkgs.runCommand "fake-control-plane.py" {} ''
    substitute ${garimpo}/scripts/fake-control-plane.py "$out" \
      --replace-fail 127.0.0.1:50051 0.0.0.0:50051
  '';

  jobs = pkgs.writeText "garimpo-jobs.nix" ''
    {name}:
    derivation {
      inherit name;
      system = "x86_64-linux";
      builder = "''${builtins.storePath "${pkgs.coreutils}"}/bin/sleep";
      args = ["infinity"];
    }
  '';

  hostBuild = pkgs.writeText "host-build.nix" ''
    derivation {
      name = "host-build";
      system = "x86_64-linux";
      builder = "''${builtins.storePath "${pkgs.coreutils}"}/bin/touch";
      args = [(builtins.placeholder "out")];
    }
  '';

  # Takes memory until only this many MiB are available, tells systemd that it is
  # done, and keeps it.
  fillMemory = pkgs.writeText "fill-memory.py" ''
    import os, socket, sys, time

    def available_mib():
        with open("/proc/meminfo") as meminfo:
            lines = dict(line.split(":") for line in meminfo)
        return int(lines["MemAvailable"].split()[0]) // 1024

    held = []
    while available_mib() > int(sys.argv[1]):
        held.append(bytearray(b"x") * (16 * 1024 * 1024))
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as systemd:
        systemd.connect(os.environ["NOTIFY_SOCKET"])
        systemd.send(b"READY=1")
    time.sleep(600)
  '';

  # Stands in for UWSM, which starts graphical-session.target the same way.
  session = pkgs.writeShellScript "session" ''
    export XDG_CURRENT_DESKTOP=Hyprland
    systemctl --user import-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP
    systemctl --user start test-session.target
    exec ${lib.getExe pkgs.xterm}
  '';

  machine = {
    imports = [./garimpo.nix];
    options.sops.secrets = lib.mkOption {
      type = lib.types.attrsOf lib.types.anything;
      default = {};
    };

    config = {
      virtualisation = {
        writableStore = true;
        additionalPaths = [jobs hostBuild];
        cores = 3;
        memorySize = 4096;
        diskSize = 4096;
        # Cage does not start on the default graphics card.
        qemu.options = ["-vga none -device virtio-gpu-pci"];
      };
      nix.settings = {
        experimental-features = ["nix-command"];
        substituters = lib.mkForce [];
      };
      networking.nftables.enable = true;
      environment.systemPackages = [pkgs.netcat python];
      environment.etc."pairing-token".text = "test-token";

      # The budgets are the desktop's own. The memory limits fit the VM.
      services.garimpo-worker = {
        enable = lib.mkForce true;
        tokenFile = lib.mkForce "/etc/pairing-token";
        serverUrl = lib.mkForce "http://100.64.0.2:50051";
        pressure.memoryAvailableMiB = lib.mkForce {
          hold = 2048;
          shed = 1536;
        };
        availabilityGate = {
          minAvailableMemoryGiB = lib.mkForce 1;
          # Don't wait 10 minutes after each game.
          hysteresisSeconds = 0;
        };
        # The VM's disk is smaller than the space that it keeps free.
        nixGc.enable = false;
      };

      # The server sits behind an interface with the tailnet's name, because
      # the worker may not reach it through any other.
      systemd.services = {
        tailnet = {
          path = [pkgs.iproute2];
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
          };
          script = ''
            ip netns add server
            ip link add tailscale0 type veth peer name eth0 netns server
            ip address add 100.64.0.1/30 dev tailscale0
            ip link set tailscale0 up
            ip -n server address add 100.64.0.2/30 dev eth0
            ip -n server link set eth0 up
          '';
        };
        control-plane = {
          wantedBy = ["multi-user.target"];
          before = ["garimpo-worker.service"];
          requires = ["tailnet.service"];
          after = ["tailnet.service"];
          environment.PYTHONPATH = protobufs;
          serviceConfig = {
            ExecStart = "${python}/bin/python3 ${controlPlane}";
            NetworkNamespacePath = "/run/netns/server";
          };
        };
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

  prelude = ''
    import json
    import time

    next_job = 0

    def queue(count: int) -> list[int]:
        global next_job
        added = []
        for _ in range(count):
            next_job += 1
            drv = machine.succeed(
                f"nix-instantiate ${jobs} --argstr name job-{next_job}"
            ).strip()
            out = machine.succeed(f"nix-store --query --outputs {drv}").strip()
            spec = json.dumps({"drv": drv, "out": out, "system": "x86_64-linux"})
            machine.succeed(
                f"echo '{spec}' > /srv/{next_job}"
                f" && mv /srv/{next_job} /srv/queue/{next_job}.json"
            )
            added.append(next_job)
        return added

    def events(kind: str) -> list[dict]:
        lines = machine.succeed("cat /srv/events.jsonl").splitlines()
        return [event for event in map(json.loads, lines) if event["event"] == kind]

    def running() -> list[int]:
        ended = {event["job"] for kind in ("released", "completed") for event in events(kind)}
        return [event["job"] for event in events("leased") if event["job"] not in ended]

    def builds() -> int:
        # Inside the worker's slice, so its memory limit holds for them.
        daemon = "/sys/fs/cgroup/garimpo.slice/garimpo-worker.slice/garimpo-nix-daemon.service"
        return int(machine.succeed(f"(cat {daemon}/nix-build-uid-*/cgroup.procs || true) | wc -l"))

    def budget() -> str:
        return events("budget")[-1]["applies"]

    def wait_for(what: str, check, timeout: int = 60) -> None:
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            if check():
                return
            time.sleep(1)
        raise Exception(f"timed out waiting for {what}: " + machine.succeed(
            "tail -n 20 /srv/events.jsonl; journalctl -u garimpo-worker -n 40 --no-pager"
        ))

    # Returns once the memory is taken, which can need 17 s on a CI runner.
    fill = "systemd-run --unit=fill --service-type=notify ${python}/bin/python3 ${fillMemory}"
  '';

  boot = name: script:
    pkgs.testers.runNixOSTest {
      inherit name;
      requiredFeatures.kvm = false;
      node.specialArgs = {inherit garimpo;};
      nodes = {inherit machine;};
      testScript = prelude + script;
    };
in {
  desktop-garimpo = boot "desktop-garimpo" ''
    user = "systemctl --user -M lorenzo@"
    machine.wait_until_succeeds(f"{user} is-active swayidle.service")
    machine.wait_for_unit("garimpo-worker.service")

    # The worker module turns on cgroups for the host's daemon too, which once
    # kept it from starting (lorenzolfm/garimpo#558).
    with subtest("The host's own Nix daemon still builds"):
        machine.succeed("su lorenzo -c 'nix-build --no-out-link ${hostBuild}'")

    with subtest("A switch starts swayidle in a session already running"):
        machine.succeed(f"{user} stop swayidle.service")
        # What switch-to-configuration does with each active target.
        machine.succeed(f"{user} start default.target")
        machine.wait_until_succeeds(f"{user} is-active swayidle.service", timeout=60)

    with subtest("A desktop in use takes four jobs"):
        machine.send_key("a")
        first = queue(12)
        wait_for("four jobs", lambda: running() == first[:4])
        machine.send_key("a")
        time.sleep(10)
        assert running() == first[:4], running()
        assert budget() == "present", budget()

    with subtest("An idle desktop takes ten"):
        wait_for("ten jobs", lambda: running() == first[:10], 180)
        wait_for("ten builds", lambda: builds() >= 10)
        assert budget() == "away", budget()

    with subtest("Low memory sheds one job, not all"):
        machine.succeed(f"{fill} 1250")
        wait_for("a shed job", lambda: events("released"))
        machine.succeed("systemctl stop fill.service")
        time.sleep(20)
        released = events("released")
        assert [event["job"] for event in released] == [first[9]], released
        assert released[0]["shed"] and "memory available" in released[0]["reason"], released
        assert running() == first[:9], running()

    with subtest("Using the desktop gives back what doesn't fit, and only that"):
        machine.send_key("a")
        wait_for("four jobs", lambda: running() == first[:4], 30)
        assert budget() == "present", budget()
        assert all(event["shed"] for event in events("released")), events("released")

    with subtest("Lorenzo pauses and resumes it without sudo"):
        machine.succeed("su lorenzo -c 'garimpo-worker-ctl pause'")
        wait_for("no jobs", lambda: running() == [] and builds() == 0, 30)
        machine.succeed("su lorenzo -c 'garimpo-worker-ctl resume'")
        wait_for("the last two jobs", lambda: running() == first[10:], 120)

    with subtest("Nobody logged in at the screen counts as away"):
        machine.send_key("a")
        wait_for("the present budget", lambda: budget() == "present", 30)
        machine.succeed(f"{user} stop swayidle.service")
        machine.systemctl("stop cage-tty1.service")
        wait_for("the away budget", lambda: budget() == "away", 120)
  '';

  desktop-garimpo-stops = boot "desktop-garimpo-stops" ''
    def stops_everything(what: str, start: str, stop: str) -> None:
        with subtest(f"{what} stops every job within seconds"):
            jobs = queue(2)
            # After pressure, the worker waits a minute before it takes jobs.
            wait_for(f"two jobs before {what}", lambda: running() == jobs, 120)
            machine.succeed(start)
            # The worker's own time, without what `start` took.
            started = time.monotonic()
            wait_for(f"no jobs during {what}", lambda: running() == [])
            took = time.monotonic() - started
            print(f"{what} stopped every job in {took:.0f} s")
            assert took <= 20, took
            # The job that went last was stopped, not shed.
            assert not events("released")[-1]["shed"], events("released")[-2:]
            machine.fail("garimpo-worker-ctl check")
            machine.succeed(stop)

    machine.wait_for_unit("garimpo-worker.service")

    game = "systemd-run --unit=game"
    stop_game = "systemctl stop game.service"
    # Two commands, so that bash stays and keeps its arguments.
    sleep = "'${pkgs.coreutils}/bin/sleep 600; true'"
    bash = "${lib.getExe pkgs.bash}"
    machine.succeed("cp ${lib.getExe pkgs.bash} /tmp/obs")

    stops_everything(
        "a Steam game", f"{game} {bash} -c {sleep} reaper SteamLaunch AppId=1", stop_game
    )
    stops_everything("PCSX2", f"{game} {bash} -c {sleep} pcsx2-qt", stop_game)
    stops_everything("DuckStation", f"{game} {bash} -c {sleep} duckstation-qt", stop_game)
    stops_everything("OBS", f"{game} /tmp/obs -c {sleep}", stop_game)
    stops_everything(
        "a backup",
        "systemd-run --unit=borgmatic ${pkgs.coreutils}/bin/sleep 600",
        "systemctl stop borgmatic.service",
    )
    stops_everything("very low memory", f"{fill} 700", "systemctl stop fill.service")
    stops_everything(
        "a very full disk",
        "size=$(df --output=size -B1 / | tail -n1); used=$(df --output=used -B1 / | tail -n1);"
        " fallocate -l $((size * 92 / 100 - used)) /filler",
        "rm /filler",
    )

    with subtest("It only reaches Garimpo over the tailnet"):
        connect = "nc -z -w 5 10.0.2.2 50051"
        machine.fail(f"su -s /bin/sh garimpo-worker -c '{connect}'")
        rules = machine.succeed("nft list table inet garimpo-worker")
        assert "packets 0 " not in rules, rules
  '';
}
