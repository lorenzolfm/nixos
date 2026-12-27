# Start real Hyprland under UWSM with our hyprland.lua, verify it exports
# WAYLAND_DISPLAY, DISPLAY and XDG_CURRENT_DESKTOP to systemd and D-Bus, then
# restart gnome-keyring so it comes back locked and prove that gcr-prompter
# opens its unlock window under Hyprland and unlocks the keyring once the
# password is entered.
{pkgs}: let
  inherit (pkgs) lib;
in
  pkgs.testers.runNixOSTest {
    name = "desktop-keyring-prompt";
    requiredFeatures.kvm = false;

    nodes.machine = {
      virtualisation = {
        cores = 2;
        memorySize = 2048;
        # Hyprland needs virtio-gpu-pci rather than the default graphics card.
        qemu.options = ["-vga none -device virtio-gpu-pci"];
      };

      networking.firewall.enable = false;
      documentation.enable = false;

      hardware.graphics.enable = true;

      environment.sessionVariables = {
        LIBGL_ALWAYS_SOFTWARE = "1";
        WLR_RENDERER_ALLOW_SOFTWARE = "1";
        AQ_NO_MODIFIERS = "1";
        # Without KVM, starting Hyprland under software GL can take longer than
        # UWSM's 30 s default.
        UWSM_WAIT_VARNAMES_TIMEOUT = "180";
      };

      programs.hyprland = {
        enable = true;
        xwayland.enable = true;
        withUWSM = true;
      };

      systemd.user.services = {
        "wayland-wm@" = {
          overrideStrategy = "asDropin";
          enableDefaultPath = false;
          serviceConfig.TimeoutStartSec = 180;
        };
        "wayland-session-waitenv" = {
          overrideStrategy = "asDropin";
          serviceConfig.TimeoutStartSec = 180;
        };
      };

      services.gnome.gnome-keyring.enable = true;

      environment.systemPackages = [
        pkgs.libsecret
        pkgs.socat
        pkgs.xdpyinfo
      ];

      users.users.lorenzo = {
        isNormalUser = true;
        uid = 1000;
        password = "testpassword";
      };

      systemd.tmpfiles.rules = [
        "d /home/lorenzo/.config 0755 lorenzo users"
        "d /home/lorenzo/.config/hypr 0755 lorenzo users"
        "L+ /home/lorenzo/.config/hypr/hyprland.lua - - - - ${../../home/.config/hypr/hyprland.lua}"
      ];

      services.greetd = {
        enable = true;
        settings.default_session = {
          user = "lorenzo";
          command = "${lib.getExe pkgs.uwsm} start -e -D Hyprland hyprland.desktop";
        };
      };
    };

    testScript = ''
      import datetime
      import json
      import time

      def as_user(command: str) -> str:
          return machine.succeed(
              f"runuser -u lorenzo -- env HOME=/home/lorenzo XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus sh -c {json.dumps(command)}"
          ).strip()

      def systemd_env() -> dict[str, str]:
          out = as_user("systemctl --user show-environment")
          env = {}
          for line in out.splitlines():
              if "=" in line:
                  k, v = line.split("=", 1)
                  env[k] = v
          return env

      hypr_sig = ""

      def hyprctl_json(subcmd: str):
          # Talk directly to Hyprland's IPC socket with a generous timeout: under
          # TCG software GL, Hyprland's render loop (vfr=false, damage_tracking=0)
          # can exceed hyprctl's hardcoded 5 s socket timeout.
          status, raw = machine.execute(
              f"printf 'j/{subcmd}' | socat -t 30 - UNIX-CONNECT:/run/user/1000/hypr/{hypr_sig}/.socket.sock"
          )
          if status != 0 or not raw.strip():
              return None
          return json.loads(raw)

      machine.wait_for_unit("user@1000.service")

      with subtest("Hyprland under UWSM reaches graphical-session.target and exports display variables"):
          deadline = time.monotonic() + 240
          while True:
              status, _ = machine.execute(
                  "runuser -u lorenzo -- env XDG_RUNTIME_DIR=/run/user/1000 systemctl --user is-active graphical-session.target"
              )
              if status == 0:
                  break
              if time.monotonic() > deadline:
                  raise Exception(
                      "graphical-session.target never became active.\n"
                      f"env: {systemd_env()}\n"
                      f"journal: {machine.succeed('journalctl _UID=1000 -n 60 --no-pager || true')}"
                  )
              time.sleep(2)

          def env_exported() -> bool:
              env = systemd_env()
              return (
                  bool(env.get("WAYLAND_DISPLAY"))
                  and bool(env.get("DISPLAY"))
                  and env.get("XDG_CURRENT_DESKTOP") == "Hyprland"
              )

          deadline = time.monotonic() + 60
          while not env_exported():
              if time.monotonic() > deadline:
                  raise Exception(f"Display variables not exported in time: {systemd_env()}")
              time.sleep(1)

          env = systemd_env()
          print(
              "Exported systemd user env:",
              {k: env.get(k) for k in ("WAYLAND_DISPLAY", "DISPLAY", "XDG_CURRENT_DESKTOP")},
          )
          hypr_sig = as_user("ls /run/user/1000/hypr | head -n1")
          # Wake lazy XWayland before timing-sensitive D-Bus prompt activation
          # under slow TCG software emulation.
          as_user(f"DISPLAY={env['DISPLAY']} xdpyinfo > /dev/null")

      with subtest("Seed a login keyring secret, then restart gnome-keyring so it comes back locked"):
          machine.succeed("pkill -u lorenzo -f gnome-keyring-daemon || true")
          machine.wait_until_fails("pgrep -u lorenzo -f gnome-keyring-daemon")
          as_user("printf '%s' testpass | /run/wrappers/bin/gnome-keyring-daemon --unlock --daemonize --components=secrets")
          as_user("printf '%s' super-secret | secret-tool store --label=test service issue-100")
          assert as_user("secret-tool lookup service issue-100") == "super-secret"

          # Simulate gnome-keyring restarting under memory pressure: kill it so
          # D-Bus reactivates it with the login keyring locked.
          machine.succeed("pkill -u lorenzo -f gnome-keyring-daemon")
          machine.wait_until_fails("pgrep -u lorenzo -f gnome-keyring-daemon")

      with subtest("Unlocking a locked keyring opens gcr-prompter on Hyprland and returns the secret"):
          # D-Bus-activate gcr-prompter with a generous timeout first: under slow
          # TCG software GL, its cold GTK3 init can exceed gnome-keyring's
          # 25 s D-Bus call timeout.
          as_user("busctl --user --timeout=120 call org.gnome.keyring.SystemPrompter / org.freedesktop.DBus.Peer Ping")
          machine.succeed(
              "runuser -u lorenzo -- env HOME=/home/lorenzo XDG_RUNTIME_DIR=/run/user/1000 "
              "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus "
              "sh -c 'secret-tool lookup service issue-100 > /tmp/secret 2> /tmp/secret.err < /dev/null &' "
              "< /dev/null > /dev/null 2>&1"
          )

          def prompter_focused() -> bool:
              win = hyprctl_json("activewindow")
              return isinstance(win, dict) and "gcr-prompter" in (
                  win.get("class", "") + win.get("initialClass", "")
              )

          deadline = time.monotonic() + 120
          while not prompter_focused():
              if time.monotonic() > deadline:
                  raise Exception(
                      "gcr-prompter window never appeared in Hyprland.\n"
                      f"clients: {hyprctl_json('clients')}\n"
                      f"secret.err: {machine.succeed('cat /tmp/secret.err || true')}\n"
                      f"journal: {machine.succeed('journalctl _UID=1000 -n 40 --no-pager || true')}"
                  )
              time.sleep(1)

          # Type the keyring password into the focused gcr-prompter dialog.
          time.sleep(1)
          machine.send_chars("testpass\n")

          machine.wait_until_succeeds("test -s /tmp/secret", timeout=datetime.timedelta(seconds=30))
          assert machine.succeed("cat /tmp/secret").strip() == "super-secret"

      with subtest("Without WAYLAND_DISPLAY and DISPLAY, gcr-prompter cannot open a window"):
          as_user("systemctl --user unset-environment WAYLAND_DISPLAY DISPLAY")
          machine.succeed("pkill -u lorenzo -f gnome-keyring-daemon")
          machine.wait_until_fails("pgrep -u lorenzo -f gnome-keyring-daemon")
          machine.succeed("pkill -u lorenzo -f gcr-prompter || true")
          machine.wait_until_fails("pgrep -u lorenzo -f gcr-prompter")

          status, out = machine.execute(
              "runuser -u lorenzo -- env HOME=/home/lorenzo XDG_RUNTIME_DIR=/run/user/1000 "
              "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus "
              "timeout 15 secret-tool lookup service issue-100"
          )
          assert status != 0 and out.strip() != "super-secret", (status, out)
          clients = hyprctl_json("clients") or []
          assert not any(
              "gcr-prompter" in (c.get("class", "") + c.get("initialClass", ""))
              for c in clients
          ), clients
    '';
  }
