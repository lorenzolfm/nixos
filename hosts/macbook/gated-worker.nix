# The pinned module checks availability before launch, then passes three
# flags the worker CLI doesn't yet accept. Reuse its gate while running.
# SIGTERM returns unfinished jobs to the queue. launchd retries on its timer.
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
    "$gate" || exit 0

    ${pkgs.lib.getExe worker} "''${args[@]}" &
    pid=$!
    stop() {
      kill -TERM "$pid" 2>/dev/null || true
      wait "$pid" || true
      exit 0
    }
    trap stop TERM INT
    while kill -0 "$pid" 2>/dev/null; do
      sleep "$interval"
      "$gate" || stop
    done
    wait "$pid"
  '';
}
