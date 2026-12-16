# Exercise the systemd drop-ins, profile wrappers and a real sandboxed
# Nix build without putting the host or guest under memory pressure.
{pkgs}: let
  probe = pkgs.writeText "oom-probe.nix" ''
    derivation {
      name = "oom-probe";
      system = builtins.currentSystem;
      builder = "/bin/sh";
      args = ["-c" "read score < /proc/self/oom_score_adj && echo $score > $out"];
    }
  '';
  # Stand in for the desktop programs. Each prints its score, then runs
  # the next program so we can also check what children inherit.
  report = pkgs.writeShellScript "report-score" ''
    # Chrome tries to lower its score at startup.
    if [[ $0 == */google-chrome* ]]; then
      echo 0 > /proc/self/oom_score_adj 2>/dev/null || true
    fi
    cat /proc/self/oom_score_adj
    "$@"
  '';
  probes = pkgs.runCommand "score-probes" {} ''
    mkdir -p "$out/bin"
    for name in cargo cargo-nextest rustc cc c++ gcc g++ ld ld.bfd ld.gold lune luned lune-mux \
      rofi vicinae ghostty nautilus google-chrome google-chrome-stable; do
      ln -s ${report} "$out/bin/$name"
    done
  '';
in
  pkgs.testers.runNixOSTest {
    name = "desktop-oom";
    requiredFeatures.kvm = false;

    nodes.machine = {
      imports = [./oom.nix];
      virtualisation.writableStore = true;
      virtualisation.additionalPaths = [probe];
      nix.enable = true;
      nix.settings.substituters = pkgs.lib.mkForce [];
      users.users.agent = {
        isNormalUser = true;
        uid = 1000;
        linger = true;
        # Exercise extraSetup on a per-user profile without the wrapped tools.
        packages = [pkgs.hello];
      };
      environment.systemPackages = [probes];
      systemd.packages = map (
        name:
          pkgs.writeTextDir "lib/systemd/user/${name}.service" ''
            [Service]
            ExecStart=${pkgs.coreutils}/bin/sleep infinity
          ''
      ) ["wayland-wm@" "wayland-session-bindpid@" "swaync"];
    };

    testScript = ''
      machine.wait_for_unit("user@1000.service")

      def agent(command: str) -> str:
          return machine.succeed(f"su - agent -c 'XDG_RUNTIME_DIR=/run/user/1000 {command}'").strip()

      wm = "wayland-wm@hyprland.desktop.service"
      for unit in [wm, "wayland-session-bindpid@123.service", "swaync.service"]:
          agent(f"systemctl --user start {unit}")
          pid = agent(f"systemctl --user show {unit} -p MainPID --value")
          assert machine.succeed(f"cat /proc/{pid}/oom_score_adj").strip() == "100"
      assert agent(f"systemctl --user show {wm} -p OOMPolicy --value") == "continue"

      run = "systemd-run --user --wait --pipe --quiet"
      assert agent(f"{run} cat /proc/self/oom_score_adj") == "200"
      assert agent(f"{run} lune luned lune-mux").split() == ["100", "100", "100"]
      # The .desktop file uses an absolute store path, bypassing the browser wrapper.
      launcher = f"{run} -p OOMScoreAdjust=100"
      assert agent(f"{launcher} rofi ${probes}/bin/google-chrome-stable").split() == ["200", "200"]
      assert agent(f"{launcher} google-chrome") == "200"
      assert agent("lune-mux cargo ${report}").split() == ["0", "800", "800"]
      assert agent("cargo-nextest ${report}").split() == ["800", "800"]
      assert agent("rustc ${report}").split() == ["800", "800"]
      assert agent("ld") == "800"

      machine.wait_for_unit("nix-daemon.socket")
      out = agent("nix-build --no-out-link ${probe}")
      assert machine.succeed(f"cat {out}").strip() == "800"
      pid = machine.succeed("systemctl show nix-daemon -p MainPID --value").strip()
      assert machine.succeed(f"cat /proc/{pid}/oom_score_adj").strip() == "0"
      assert machine.succeed("systemctl show nix-daemon -p OOMPolicy --value").strip() == "continue"
    '';
  }
