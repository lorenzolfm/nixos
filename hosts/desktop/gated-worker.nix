# The pinned module passes gate flags the worker doesn't accept yet. Check the
# gate here while the worker runs. On SIGTERM the worker takes no new jobs and
# returns the running ones to the queue. The module's timer starts it again once
# the gate passes.
{
  pkgs,
  worker,
}:
pkgs.writeShellApplication {
  name = "garimpo-gated-worker";
  runtimeInputs = [pkgs.coreutils];
  text = ''
    args=()
    while (( $# )); do
      case "$1" in
        --gate-cmd) gate=$2; shift 2 ;;
        --gate-interval-secs) interval=$2; shift 2 ;;
        --hysteresis-secs) shift 2 ;;
        *) args+=("$1"); shift ;;
      esac
    done
    : "''${gate:?}" "''${interval:?}"

    ${pkgs.lib.getExe worker} "''${args[@]}" &
    pid=$!
    stop() {
      echo "stopping: $1" >&2
      kill -TERM "$pid" 2>/dev/null || true
      wait "$pid" || true
      exit 0
    }
    trap 'stop "received a signal"' TERM INT
    while kill -0 "$pid" 2>/dev/null; do
      sleep "$interval"
      "$gate" || stop "the desktop is in use or short of memory or disk"
    done
    status=0
    wait "$pid" || status=$?
    exit "$status"
  '';
}
