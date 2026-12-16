# The kernel adds oom_score_adj to a process's memory usage when choosing
# a victim. Lose a build before an app, and an app before the session.
{
  lib,
  pkgs,
  ...
}: let
  session = 100;
  app = 200;
  build = 800;
in {
  systemd = {
    services.nix-daemon.serviceConfig.OOMPolicy = "continue";

    # Chrome tries to reset its score to 0. The floor set by PID 1 makes
    # that fail under the user manager, preserving the launcher's 200.
    # A separate login scope has no such floor.
    services."user@".serviceConfig.OOMScoreAdjust = session;
    user = {
      settings.Manager.DefaultOOMScoreAdjust = app;
      services =
        lib.genAttrs [
          "wayland-wm@" # UWSM starts Hyprland here. Waybar is its child.
          "wayland-session-bindpid@" # UWSM ends the session if this exits.
          "swaync"
          "dbus-broker"
          "gcr-ssh-agent"
          "pipewire"
          "pipewire-pulse"
          "wireplumber"
          "xdg-desktop-portal"
          "xdg-desktop-portal-gtk"
          "xdg-desktop-portal-hyprland"
          "xdg-document-portal"
          "xdg-permission-store"
        ] (name: {
          overrideStrategy = "asDropin";
          # These units come from the packages. Don't replace the session
          # PATH with NixOS's minimal service PATH by adding a drop-in.
          enableDefaultPath = lib.mkIf (name == "swaync" || lib.hasPrefix "xdg-" name) false;
          serviceConfig = {
            OOMScoreAdjust = session;
            # Apps launched directly by Hyprland can share its cgroup.
            # Losing one must not make systemd stop the whole session.
            OOMPolicy = lib.mkIf (name == "wayland-wm@") "continue";
          };
        });
    };
  };

  # Wrap the executables in the system profile, which non-interactive
  # agent shells use too. Keep the original store paths for exec.
  environment.extraSetup = ''
    source ${pkgs.makeWrapper}/nix-support/setup-hook
    wrap_commands() {
      local adjust=$1 name path target
      shift
      for name in "$@"; do
        path="$out/bin/$name"
        # NixOS reuses this hook for each user's smaller package set.
        [[ -L "$path" ]] || continue
        target=$(readlink "$path")
        rm "$path"
        makeWrapper "$target" "$path" --run "$adjust || true"
      done
    }

    # Apps started directly by Hyprland or Waybar inherit the session
    # score. Swappy and pavucontrol live in the per-user profile.
    wrap_commands 'echo ${toString app} > /proc/self/oom_score_adj' \
      rofi vicinae ghostty nautilus google-chrome google-chrome-stable \
      librepods swappy pavucontrol

    # A login scope already gives lune 0. Only lower the score when
    # starting it from an app such as a graphical terminal.
    wrap_commands '
      if (( $(</proc/self/oom_score_adj) > ${toString session} )); then
        echo ${toString session} > /proc/self/oom_score_adj
      fi' lune luned lune-mux

    # Cargo's linkers and tests inherit this. Wrap rustc too: a shared
    # sccache server may have been started outside this Cargo process tree.
    wrap_commands 'echo ${toString build} > /proc/self/oom_score_adj' \
      cargo cargo-nextest rustc cc c++ gcc g++ ld ld.bfd ld.gold
  '';

  # Nix forks a worker per connection. The sandbox hook runs in a child
  # of that worker before it forks the builder. Adjust the worker so its
  # builds inherit the score, leaving the listening daemon alone.
  nix.settings.pre-build-hook = pkgs.writeShellScript "nix-build-oom-score" ''
    if [[ $(<"/proc/$PPID/comm") == nix-daemon ]]; then
      echo ${toString build} > "/proc/$PPID/oom_score_adj"
    fi
  '';
}
