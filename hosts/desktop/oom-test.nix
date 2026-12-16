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
    if [[ $0 == */google-chrome ]]; then
      echo 0 > /proc/self/oom_score_adj 2>/dev/null || true
    fi
    cat /proc/self/oom_score_adj
    "$@"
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
      };
      environment.systemPackages = [
        (pkgs.runCommand "score-probes" {} ''
          mkdir -p "$out/bin"
          for name in cargo cargo-nextest rustc cc c++ gcc g++ ld ld.bfd ld.gold lune luned lune-mux \
            rofi vicinae ghostty nautilus google-chrome google-chrome-stable; do
            ln -s ${report} "$out/bin/$name"
          done
        '')
      ];
      systemd.packages = [
        (pkgs.writeTextDir "lib/systemd/user/wayland-wm@.service" ''
          [Service]
          ExecStart=${pkgs.coreutils}/bin/sleep infinity
        '')
      ];
    };

    testScript = ''
      machine.wait_for_unit("user@1000.service")

      def agent(command: str) -> str:
          return machine.succeed(f"su - agent -c 'XDG_RUNTIME_DIR=/run/user/1000 {command}'").strip()

      wm = "wayland-wm@hyprland.desktop.service"
      agent(f"systemctl --user start {wm}")
      pid = agent(f"systemctl --user show {wm} -p MainPID --value")
      assert machine.succeed(f"cat /proc/{pid}/oom_score_adj").strip() == "100"

      run = "systemd-run --user --wait --pipe --quiet"
      assert agent(f"{run} cat /proc/self/oom_score_adj") == "200"
      assert agent(f"{run} lune luned lune-mux").split() == ["100", "100", "100"]
      assert agent(f"{run} -p OOMScoreAdjust=100 rofi google-chrome").split() == ["200", "200"]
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
