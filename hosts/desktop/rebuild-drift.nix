# Periodic user-level check that warns when the running NixOS generation is
# behind `main` (or `origin/main`).
#
# Chosen over unattended `system.autoUpgrade` so merged changes never trigger a
# surprise multi-GB Nix build during low disk space, never conflict with live
# tool edits in the out-of-store `home/` checkout, and never restart system
# services (`docker`, `tailscaled`, `openssh`) mid-flow.
{
  lib,
  pkgs,
  ...
}: let
  repo = "/home/lorenzo/.config/nixos/main";
  remoteUrl = "https://github.com/lorenzolfm/nixos.git";

  driftCheck = pkgs.writeShellApplication {
    name = "nixos-drift-check";
    runtimeInputs = [
      pkgs.coreutils
      pkgs.git
      pkgs.libnotify
    ];
    text = ''
      repo=${lib.escapeShellArg repo}
      remote_url=${lib.escapeShellArg remoteUrl}
      state_file=""
      if [ -n "''${XDG_RUNTIME_DIR:-}" ] && [ -d "$XDG_RUNTIME_DIR" ]; then
        state_file="$XDG_RUNTIME_DIR/nixos-drift-last-notified"
      fi

      if [ ! -d "$repo" ]; then
        exit 0
      fi

      local_rev="$(git --no-optional-locks -C "$repo" rev-parse --verify --quiet HEAD 2>/dev/null || true)"
      if [[ ! "$local_rev" =~ ^[0-9a-f]{40}$ ]]; then
        exit 0
      fi

      # Read-only check against GitHub's `main` (falls back silently if offline).
      remote_rev="$(
        GIT_TERMINAL_PROMPT=0 timeout 5 \
          git --no-optional-locks ls-remote --quiet "$remote_url" refs/heads/main 2>/dev/null \
          | cut -f1 || true
      )"
      if [[ ! "$remote_rev" =~ ^[0-9a-f]{40}$ ]]; then
        remote_rev=""
      fi

      running_rev=""
      if [ -r /etc/nixos-revision ]; then
        raw_rev="$(tr -d '[:space:]' </etc/nixos-revision)"
        raw_rev="''${raw_rev%-dirty}"
        if [[ "$raw_rev" =~ ^[0-9a-f]{40}$ ]]; then
          running_rev="$raw_rev"
        fi
      fi

      target_rev="$local_rev"
      target_label="main"
      if [ -n "$remote_rev" ] \
        && [ "$remote_rev" != "$local_rev" ] \
        && ! git --no-optional-locks -C "$repo" merge-base --is-ancestor "$remote_rev" "$local_rev" 2>/dev/null; then
        target_rev="$remote_rev"
        target_label="origin/main"
      fi

      behind=0
      summary=""
      if [ -n "$running_rev" ]; then
        if [ "$running_rev" != "$target_rev" ]; then
          behind=1
          short_run="''${running_rev:0:7}"
          short_target="''${target_rev:0:7}"
          if [ "$target_rev" = "$local_rev" ] && git --no-optional-locks -C "$repo" merge-base --is-ancestor "$running_rev" "$local_rev" 2>/dev/null; then
            count="$(git --no-optional-locks -C "$repo" rev-list --count "$running_rev..$local_rev" 2>/dev/null || echo "?")"
            subject="$(git --no-optional-locks -C "$repo" log -1 --format=%s "$local_rev" 2>/dev/null || true)"
            summary="Running NixOS ($short_run) is $count commit(s) behind main ($short_target: $subject). Run 'rebuild'."
          elif [ "$target_label" = "origin/main" ]; then
            summary="Running NixOS ($short_run) is behind origin/main ($short_target). Pull main and run 'rebuild'."
          else
            summary="Running NixOS ($short_run) differs from main ($short_target). Run 'rebuild'."
          fi
        fi
      else
        # Fallback for generations built before /etc/nixos-revision existed.
        if [ "$target_label" = "origin/main" ]; then
          behind=1
          short_target="''${target_rev:0:7}"
          summary="Running NixOS generation predates origin/main ($short_target). Pull main and run 'rebuild'."
        else
          sys_mtime="$(stat -c %Y /run/current-system 2>/dev/null || true)"
          head_time="$(git --no-optional-locks -C "$repo" log -1 --format=%ct "$local_rev" 2>/dev/null || true)"
          if [[ "$sys_mtime" =~ ^[0-9]+$ ]] && [[ "$head_time" =~ ^[0-9]+$ ]] && [ "$sys_mtime" -gt 0 ] && [ "$head_time" -gt "$sys_mtime" ]; then
            behind=1
            short_local="''${local_rev:0:7}"
            subject="$(git --no-optional-locks -C "$repo" log -1 --format=%s "$local_rev" 2>/dev/null || true)"
            summary="Running NixOS generation predates main ($short_local: $subject). Run 'rebuild'."
          fi
        fi
      fi

      if [ "$behind" -eq 0 ]; then
        if [ -n "$state_file" ]; then
          rm -f "$state_file"
        fi
        exit 0
      fi

      printf 'nixos-drift-check: %s\n' "$summary" >&2

      if [ -n "$state_file" ]; then
        last_notified=""
        if [ -r "$state_file" ]; then
          last_notified="$(cat "$state_file" 2>/dev/null || true)"
        fi
        if [ "$last_notified" != "$target_rev" ]; then
          if timeout 5 notify-send --app-name=nixos-drift-check "NixOS rebuild needed" "$summary" 2>/dev/null; then
            printf '%s\n' "$target_rev" >"$state_file"
          fi
        fi
      fi
    '';
  };
in {
  environment.systemPackages = [driftCheck];

  systemd.user = {
    services.nixos-drift-check = {
      description = "Warn when the running NixOS generation is behind main";
      serviceConfig = {
        Type = "oneshot";
        ExecStart = lib.getExe driftCheck;
      };
    };

    timers.nixos-drift-check = {
      description = "Periodically check whether the running NixOS generation is behind main";
      wantedBy = ["timers.target"];
      timerConfig = {
        OnStartupSec = "2m";
        OnUnitActiveSec = "30m";
        RandomizedDelaySec = "1m";
        Unit = "nixos-drift-check.service";
      };
    };
  };
}
