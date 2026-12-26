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
  # An agent isn't a bash script, so BASH_ENV must not change its own score.
  agentProbe = pkgs.writeScript "agent-probe" ''
    #!${pkgs.dash}/bin/dash
    cat /proc/self/oom_score_adj
    exec "$@"
  '';
  agents = ["claude" "codex" "agy" "pi"];
  buildTools = ["cargo" "cargo-nextest" "rustc" "cc" "c++" "gcc" "g++" "ld" "ld.bfd" "ld.gold"];
  launchers = ["rofi" "vicinae"];
  apps = ["ghostty" "nautilus" "librepods" "google-chrome" "google-chrome-stable"];
  userApps = ["swappy" "pavucontrol"];
  lune = ["lune" "luned" "lune-mux"];
  probesFor = names:
    pkgs.linkFarm "score-probes" (map (name: {
        name = "bin/${name}";
        path = report;
      })
      names);
  probes = probesFor (buildTools ++ launchers ++ apps ++ lune);
  agentProbes = pkgs.linkFarm "agent-probes" (map (name: {
      name = "bin/${name}";
      path = agentProbe;
    })
    agents);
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
        # Match the desktop's smaller per-user profile, without the build tools.
        packages = [(probesFor userApps)];
      };
      environment.systemPackages = [probes agentProbes];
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
      manager = machine.succeed("systemctl show user@1000.service -p MainPID --value").strip()
      assert machine.succeed(f"cat /proc/{manager}/oom_score_adj").strip() == "100"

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
      for command in ${builtins.toJSON lune}:
          assert agent(f"{run} {command}") == "100", command
          assert agent(command) == "0", command

      # Hyprland and Waybar launch these directly from the session.
      session = f"{run} -p OOMScoreAdjust=100"
      for command in ${builtins.toJSON (apps ++ userApps)}:
          assert agent(f"{session} {command}") == "200", command

      # The .desktop file bypasses the wrapper. Verify that the browser
      # probe really can reset 200 to 0 without the user manager's floor.
      browser = "${probes}/bin/google-chrome-stable"
      assert agent(f"choom --adjust 200 -- {browser}") == "0"
      for launcher in ${builtins.toJSON launchers}:
          launcher_score, browser_score = agent(f"{session} {launcher} {browser}").split()
          assert launcher_score == "200", launcher
          assert browser_score == "200", launcher

      for tool in ${builtins.toJSON buildTools}:
          mux_score, tool_score, child_score = agent(f"lune-mux {tool} ${report}").split()
          assert mux_score == "0", tool
          assert tool_score == "800", tool
          assert child_score == "800", tool

      # The cargo of a dev shell has no wrapper. It gets its score from the
      # shell that the agent opens, and so does what it starts.
      dev_cargo = "${probes}/bin/cargo ${report}"
      for name in ${builtins.toJSON agents}:
          for shell in ["bash -c", "bash -lc"]:
              scores = agent(f"lune-mux {name} {shell} \"{dev_cargo}\"").split()
              assert scores == ["0", "0", "800", "800"], (name, shell, scores)
          # An app or luned must not keep that score if an agent starts it.
          for command, score in [("nautilus", "200"), ("luned", "100")]:
              scores = agent(f"{name} bash -c {command}").split()
              assert scores == ["0", score], (name, command, scores)

      machine.wait_for_unit("nix-daemon.socket")
      out = agent("nix-build --no-out-link ${probe}")
      assert machine.succeed(f"cat {out}").strip() == "800"
      pid = machine.succeed("systemctl show nix-daemon -p MainPID --value").strip()
      assert machine.succeed(f"cat /proc/{pid}/oom_score_adj").strip() == "0"
      assert machine.succeed("systemctl show nix-daemon -p OOMPolicy --value").strip() == "continue"
    '';
  }
