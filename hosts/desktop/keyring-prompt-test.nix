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
      import dataclasses
      import datetime
      import json
      import shlex
      import time
      from typing import Any, Callable, TypeVar

      T = TypeVar("T")

      USER_NAME = "lorenzo"
      USER_UID = 1000
      USER_HOME = "/home/lorenzo"
      RUNTIME_DIR = f"/run/user/{USER_UID}"
      DBUS_ADDRESS = f"unix:path={RUNTIME_DIR}/bus"
      HYPRCTL_SUBCOMMANDS = frozenset({"activewindow", "clients"})

      @dataclasses.dataclass(frozen=True)
      class HyprlandSession:
          wayland_display: str
          display: str
          xdg_current_desktop: str
          instance_signature: str
          socket_path: str

          def __post_init__(self) -> None:
              assert self.wayland_display != "", "WAYLAND_DISPLAY must be non-empty"
              assert self.display.startswith(":"), f"Unexpected DISPLAY: {self.display!r}"
              assert self.xdg_current_desktop == "Hyprland", (
                  f"Unexpected XDG_CURRENT_DESKTOP: {self.xdg_current_desktop!r}"
              )
              assert self.instance_signature != "", "HYPRLAND_INSTANCE_SIGNATURE must be non-empty"
              assert "/" not in self.instance_signature, (
                  f"Path separator in HYPRLAND_INSTANCE_SIGNATURE: {self.instance_signature!r}"
              )
              assert not any(ch.isspace() for ch in self.instance_signature), (
                  f"Whitespace in HYPRLAND_INSTANCE_SIGNATURE: {self.instance_signature!r}"
              )
              assert self.socket_path == f"{RUNTIME_DIR}/hypr/{self.instance_signature}/.socket.sock"

      def user_shell_cmd(command: str) -> str:
          assert isinstance(command, str)
          assert command.strip() != ""
          return (
              f"runuser -u {USER_NAME} -- env "
              f"HOME={USER_HOME} "
              f"XDG_RUNTIME_DIR={RUNTIME_DIR} "
              f"DBUS_SESSION_BUS_ADDRESS={DBUS_ADDRESS} "
              f"sh -c {shlex.quote(command)}"
          )

      def as_user(command: str) -> str:
          assert command.strip() != ""
          out = machine.succeed(user_shell_cmd(command)).strip()
          assert isinstance(out, str)
          return out

      def systemd_env() -> dict[str, str]:
          out = as_user("systemctl --user show-environment")
          assert out != "", "systemctl --user show-environment returned empty output"
          env: dict[str, str] = {}
          for line in out.splitlines():
              if "=" in line:
                  key, value = line.split("=", 1)
                  assert key != "", f"Malformed environment line: {line!r}"
                  env[key] = value
          return env

      def parse_hyprland_session(raw_env: dict[str, str]) -> HyprlandSession | None:
          assert isinstance(raw_env, dict)
          wayland_display = raw_env.get("WAYLAND_DISPLAY", "")
          display = raw_env.get("DISPLAY", "")
          desktop = raw_env.get("XDG_CURRENT_DESKTOP", "")
          signature = raw_env.get("HYPRLAND_INSTANCE_SIGNATURE", "")
          if not wayland_display:
              return None
          if not display.startswith(":"):
              return None
          if desktop != "Hyprland":
              return None
          if not signature:
              return None
          socket_path = f"{RUNTIME_DIR}/hypr/{signature}/.socket.sock"
          status, _ = machine.execute(f"test -S {shlex.quote(socket_path)}")
          if status != 0:
              return None
          return HyprlandSession(
              wayland_display=wayland_display,
              display=display,
              xdg_current_desktop=desktop,
              instance_signature=signature,
              socket_path=socket_path,
          )

      def _hyprctl_raw(session: HyprlandSession, subcommand: str) -> tuple[int, str]:
          assert isinstance(session, HyprlandSession)
          assert subcommand in HYPRCTL_SUBCOMMANDS, f"Unsupported hyprctl subcommand: {subcommand!r}"
          # Talk directly to Hyprland's IPC socket with a generous timeout: under
          # TCG software GL, Hyprland's render loop (vfr=false, damage_tracking=0)
          # can exceed hyprctl's hardcoded 5 s socket timeout.
          endpoint = f"UNIX-CONNECT:{session.socket_path}"
          return machine.execute(
              f"printf 'j/%s' {shlex.quote(subcommand)} | "
              f"socat -t 30 - {shlex.quote(endpoint)}"
          )

      def hyprctl_active_window(session: HyprlandSession) -> dict[str, Any] | None:
          status, raw = _hyprctl_raw(session, "activewindow")
          if status != 0 or not raw.strip():
              return None
          try:
              parsed = json.loads(raw)
          except json.JSONDecodeError:
              return None
          assert isinstance(parsed, dict), f"Unexpected activewindow payload: {parsed!r}"
          return parsed

      def hyprctl_clients(session: HyprlandSession) -> list[dict[str, Any]]:
          status, raw = _hyprctl_raw(session, "clients")
          if status != 0 or not raw.strip():
              raise Exception(f"Hyprland clients IPC failed (status={status}, raw={raw!r})")
          parsed = json.loads(raw)
          assert isinstance(parsed, list), f"Unexpected clients payload: {parsed!r}"
          assert all(isinstance(item, dict) for item in parsed), f"Non-dict client entry: {parsed!r}"
          return parsed

      def poll_until(
          probe: Callable[[], T | None],
          timeout_seconds: int,
          interval_seconds: int,
          on_timeout: Callable[[], str],
      ) -> T:
          assert timeout_seconds > 0
          assert interval_seconds > 0
          attempts_max = (timeout_seconds // interval_seconds) + 1
          assert attempts_max >= 1
          deadline = time.monotonic() + timeout_seconds
          for _ in range(attempts_max):
              result = probe()
              if result is not None:
                  return result
              if time.monotonic() >= deadline:
                  break
              time.sleep(interval_seconds)
          raise Exception(on_timeout())

      def is_gcr_prompter_window(window: dict[str, Any]) -> bool:
          assert isinstance(window, dict)
          window_class = str(window.get("class", "")) + str(window.get("initialClass", ""))
          return "gcr-prompter" in window_class

      machine.wait_for_unit(f"user@{USER_UID}.service", timeout=datetime.timedelta(seconds=60))

      with subtest("Hyprland under UWSM reaches graphical-session.target and exports display variables"):
          def probe_graphical_session() -> bool | None:
              status, _ = machine.execute(
                  user_shell_cmd("systemctl --user is-active graphical-session.target")
              )
              return True if status == 0 else None

          def on_graphical_session_timeout() -> str:
              status, env_out = machine.execute(user_shell_cmd("systemctl --user show-environment"))
              env_repr = env_out.strip() if status == 0 else f"<failed status={status}: {env_out.strip()}>"
              journal = machine.succeed(f"journalctl _UID={USER_UID} -n 60 --no-pager || true")
              return (
                  "graphical-session.target never became active.\n"
                  f"env: {env_repr}\n"
                  f"journal: {journal}"
              )

          poll_until(
              probe_graphical_session,
              timeout_seconds=240,
              interval_seconds=2,
              on_timeout=on_graphical_session_timeout,
          )

          session = poll_until(
              lambda: parse_hyprland_session(systemd_env()),
              timeout_seconds=60,
              interval_seconds=1,
              on_timeout=lambda: f"Display variables not exported in time: {systemd_env()}",
          )
          print(
              "Exported systemd user env:",
              {
                  "WAYLAND_DISPLAY": session.wayland_display,
                  "DISPLAY": session.display,
                  "XDG_CURRENT_DESKTOP": session.xdg_current_desktop,
              },
          )
          # Wake lazy XWayland before timing-sensitive D-Bus prompt activation
          # under slow TCG software emulation.
          as_user(f"DISPLAY={shlex.quote(session.display)} xdpyinfo > /dev/null")

      with subtest("Seed a login keyring secret, then restart gnome-keyring so it comes back locked"):
          machine.succeed(f"pkill -u {USER_NAME} -f gnome-keyring-daemon || true")
          machine.wait_until_fails(
              f"pgrep -u {USER_NAME} -f gnome-keyring-daemon",
              timeout=datetime.timedelta(seconds=30),
          )
          as_user("printf '%s' testpass | ${pkgs.gnome-keyring}/bin/gnome-keyring-daemon --unlock --daemonize --components=secrets")
          as_user("printf '%s' super-secret | secret-tool store --label=test service issue-100")
          assert as_user("secret-tool lookup service issue-100") == "super-secret"

          # Simulate gnome-keyring restarting under memory pressure: kill it so
          # D-Bus reactivates it with the login keyring locked.
          machine.succeed(f"pkill -u {USER_NAME} -f gnome-keyring-daemon")
          machine.wait_until_fails(
              f"pgrep -u {USER_NAME} -f gnome-keyring-daemon",
              timeout=datetime.timedelta(seconds=30),
          )

      with subtest("Unlocking a locked keyring opens gcr-prompter on Hyprland and returns the secret"):
          # D-Bus-activate gcr-prompter with a generous timeout first: under slow
          # TCG software GL, its cold GTK3 init can exceed gnome-keyring's
          # 25 s D-Bus call timeout.
          as_user("busctl --user --timeout=120 call org.gnome.keyring.SystemPrompter / org.freedesktop.DBus.Peer Ping")

          lookup_out = f"{RUNTIME_DIR}/secret-lookup.out"
          lookup_err = f"{RUNTIME_DIR}/secret-lookup.err"
          lookup_rc = f"{RUNTIME_DIR}/secret-lookup.rc"
          lookup_rc_tmp = f"{RUNTIME_DIR}/secret-lookup.rc.tmp"
          q_out = shlex.quote(lookup_out)
          q_err = shlex.quote(lookup_err)
          q_rc = shlex.quote(lookup_rc)
          q_rc_tmp = shlex.quote(lookup_rc_tmp)
          bg_lookup = (
              f"rm -f {q_out} {q_err} {q_rc} {q_rc_tmp} && "
              f"(secret-tool lookup service issue-100 > {q_out} 2> {q_err}; "
              f"printf '%s\\n' $? > {q_rc_tmp} && mv {q_rc_tmp} {q_rc}) "
              "</dev/null >/dev/null 2>&1 &"
          )
          machine.succeed(f"{user_shell_cmd(bg_lookup)} < /dev/null > /dev/null 2>&1")

          def probe_prompter_focused() -> dict[str, Any] | None:
              window = hyprctl_active_window(session)
              if window is None:
                  return None
              return window if is_gcr_prompter_window(window) else None

          def on_prompter_timeout() -> str:
              try:
                  clients_repr = repr(hyprctl_clients(session))
              except Exception as exc:
                  clients_repr = f"<ipc error: {exc}>"
              secret_err = machine.succeed(f"cat {q_err} || true")
              journal = machine.succeed(f"journalctl _UID={USER_UID} -n 40 --no-pager || true")
              return (
                  "gcr-prompter window never appeared in Hyprland.\n"
                  f"clients: {clients_repr}\n"
                  f"secret.err: {secret_err}\n"
                  f"journal: {journal}"
              )

          poll_until(
              probe_prompter_focused,
              timeout_seconds=120,
              interval_seconds=1,
              on_timeout=on_prompter_timeout,
          )

          # Type the keyring password into the focused gcr-prompter dialog.
          time.sleep(1)
          machine.send_chars("testpass\n")

          machine.wait_until_succeeds(
              f"test -f {q_rc}",
              timeout=datetime.timedelta(seconds=30),
          )
          lookup_status = machine.succeed(f"cat {q_rc}").strip()
          if lookup_status != "0":
              secret_err = machine.succeed(f"cat {q_err} || true")
              raise AssertionError(f"secret-tool lookup failed (rc={lookup_status}): {secret_err}")
          assert machine.succeed(f"cat {q_out}").strip() == "super-secret"

      with subtest("Without WAYLAND_DISPLAY and DISPLAY, gcr-prompter cannot open a window"):
          as_user("systemctl --user unset-environment WAYLAND_DISPLAY DISPLAY")
          env_after_unset = systemd_env()
          assert "WAYLAND_DISPLAY" not in env_after_unset, env_after_unset
          assert "DISPLAY" not in env_after_unset, env_after_unset

          machine.succeed(f"pkill -u {USER_NAME} -f gnome-keyring-daemon")
          machine.wait_until_fails(
              f"pgrep -u {USER_NAME} -f gnome-keyring-daemon",
              timeout=datetime.timedelta(seconds=30),
          )
          machine.succeed(f"pkill -u {USER_NAME} -f gcr-prompter || true")
          machine.wait_until_fails(
              f"pgrep -u {USER_NAME} -f gcr-prompter",
              timeout=datetime.timedelta(seconds=30),
          )

          status, out = machine.execute(
              user_shell_cmd("timeout 15 secret-tool lookup service issue-100")
          )
          assert status != 0, (status, out)
          assert out.strip() != "super-secret", (status, out)
          clients = hyprctl_clients(session)
          assert not any(is_gcr_prompter_window(client) for client in clients), clients
    '';
  }
