# The pinned module passes gate flags the worker doesn't accept yet. Check the
# gate here before the worker starts and while it runs. On SIGTERM the worker takes no new jobs and
# returns the running ones to the queue. The module's timer starts it again once
# the gate passes.
{
  pkgs,
  worker,
  # How long the worker may take to return its jobs. Without a limit, a server it
  # can't reach keeps it busy for two minutes, and a hung worker never stops.
  stopTimeoutSeconds,
  # Load from the jobs can slow the gate down. No answer counts as no.
  gateTimeoutSeconds ? 30,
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

    # Since the garimpo pin of 2026-12-21 the module checks the gate before a
    # start only on a schedule, so check it here too: a closed gate ends the
    # start cleanly, and the module's timer tries again.
    if ! timeout ${toString gateTimeoutSeconds} "$gate"; then
      echo "not starting: the desktop is in use or short of memory or disk" >&2
      exit 0
    fi

    ${pkgs.lib.getExe worker} "''${args[@]}" &
    pid=$!
    stop() {
      echo "stopping: $1" >&2
      kill -TERM "$pid" 2>/dev/null || true
      # systemd ends this timer with the service.
      { sleep ${toString stopTimeoutSeconds}; kill -KILL "$pid"; } 2>/dev/null &
      wait "$pid" || true
      exit 0
    }
    trap 'stop "received a signal"' TERM INT
    while kill -0 "$pid" 2>/dev/null; do
      sleep "$interval"
      timeout ${toString gateTimeoutSeconds} "$gate" ||
        stop "the desktop is in use or short of memory or disk, or the gate hung"
    done
    status=0
    wait "$pid" || status=$?
    exit "$status"
  '';
}
