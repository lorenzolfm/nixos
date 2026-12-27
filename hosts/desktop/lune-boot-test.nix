# Boot the units of lune-boot.nix with stand-ins for lune and gh, and nobody
# logged in.
{pkgs}: let
  bin = name: text: pkgs.writeShellScriptBin name text;
  tools = [
    (bin "gh" "test -e /tmp/github")
    (bin "lune" "test -e /tmp/luned-runs || exit 5")
    (bin "luned" ''
      # The real one can't take a session of its own as a group's leader.
      [[ $(ps -o pgid= -p $$) -ne $$ ]] || exit 1
      echo "$PATH" >> /tmp/luned-runs
      exec sleep infinity
    '')
  ];
  helpers = pkgs.writeShellScript "at-boot.sh" ''
    cp /tmp/luned-runs /tmp/helpers-ran
    setsid --fork sleep 1000000
  '';
in
  pkgs.testers.runNixOSTest {
    name = "desktop-lune-boot";
    requiredFeatures.kvm = false;

    nodes.machine = {
      imports = [./lune-boot.nix];
      programs.fish.enable = true;
      environment.systemPackages = tools;
      users.users.lorenzo = {
        isNormalUser = true;
        uid = 1000;
      };
      users.users.other = {
        isNormalUser = true;
        uid = 1001;
        linger = true;
      };
      systemd.tmpfiles.rules = let
        dir = "/home/lorenzo/.local";
      in
        map (sub: "d ${dir}${sub} 0755 lorenzo users") ["" "/state" "/state/lune" "/state/lune/Orchestrator" "/state/lune/Orchestrator/bin"]
        ++ ["L+ ${dir}/state/lune/Orchestrator/bin/at-boot.sh - - - - ${helpers}"];
    };

    testScript = ''
      def user(command: str, uid: int = 1000) -> str:
          name = {1000: "lorenzo", 1001: "other"}[uid]
          return machine.succeed(f"su - {name} -c 'XDG_RUNTIME_DIR=/run/user/{uid} systemctl --user {command}'").strip()

      # No GitHub yet: lune waits, and so do the helpers.
      machine.wait_for_unit("user@1000.service")
      machine.wait_until_succeeds("pgrep -f start-lune")
      machine.sleep(8)
      machine.fail("test -e /tmp/luned-runs -o -e /tmp/helpers-ran")

      machine.succeed("touch /tmp/github")
      machine.wait_until_succeeds("test -e /tmp/helpers-ran")
      machine.succeed("grep -q /run/current-system/sw/bin /tmp/luned-runs")

      # It is what the units started, and it outlives them.
      for unit in ["lune", "lune-helpers"]:
          assert user(f"show {unit} -p ActiveState --value") == "active"
          user(f"stop {unit}")
      machine.succeed("pgrep -f 'sleep infinity'", "pgrep -f 'sleep 1000000'")

      # A luned that runs is left alone, and no other user gets one.
      user("start lune")
      assert machine.succeed("wc -l < /tmp/luned-runs").strip() == "1"
      machine.wait_for_unit("user@1001.service")
      assert user("show lune -p ActiveState --value", 1001) == "inactive"
    '';
  }
