# The pinned module passes gate flags the CLI doesn't yet accept. Reuse
# its gate while running. SIGTERM releases the lease and launchd retries.
# launchd drops the job's output, so the reason for each stop goes to the
# system log: log show --last 1d --predicate 'eventMessage CONTAINS "garimpo-gate"'
{
  pkgs,
  worker,
  tailscale,
  ifconfig ? "/sbin/ifconfig",
  logger ? "/usr/bin/logger",
}:
pkgs.writeShellApplication {
  name = "garimpo-gated-worker";
  runtimeInputs = [pkgs.coreutils pkgs.gawk pkgs.jq];
  text = ''
    args=()
    while (( $# )); do
      case "$1" in
        --server) server=$2; shift 2 ;;
        --gate-cmd) gate=$2; shift 2 ;;
        --gate-interval-secs) interval=$2; shift 2 ;;
        --hysteresis-secs) shift 2 ;;
        *) args+=("$1"); shift ;;
      esac
    done

    : "''${gate:?}" "''${interval:?}" "''${server:?}"

    log() {
      ${logger} -t garimpo-gate "garimpo-gate: $1" || true
    }
    # The gate only says yes or no, so report what it looks at.
    log_gate() {
      local disk
      disk=$(df --output=pcent / | tail -n1 | tr -dc '0-9') || disk=unknown
      log "$1: availability gate closed (disk at $disk%, or /var/run/garimpo-worker/inhibit exists)"
    }

    if ! "$gate"; then
      log_gate "not starting"
      exit 0
    fi

    # Use the local daemon's peer map, never network DNS. Match the tunnel
    # by its own address so another VPN's utun cannot be selected by order.
    host=''${server#http://}
    tailnet() {
      local addresses source peer interface
      addresses=$(timeout 20 ${pkgs.lib.getExe tailscale} status --json |
        jq -er --arg name "''${host%:*}." '
          def ipv4:
            .TailscaleIPs[] | select(startswith("100.")) |
            select(split(".") | map(tonumber) | length == 4 and .[1] >= 64 and .[1] <= 127);
          select(.BackendState == "Running") |
          [.Self | ipv4] as $local |
          [.Peer[] | select(.DNSName == $name and .Online) | ipv4] as $remote |
          select(($local | length) == 1 and ($remote | length) == 1) |
          ($local + $remote) | @tsv
        ') || return 1
      read -r source peer <<< "$addresses"
      interface=$(${ifconfig} -a | awk -v ip="$source" '
        /^[^[:space:]]/ {split($1, parts, ":"); dev = parts[1]}
        $1 == "inet" && $2 == ip && dev ~ /^utun[0-9]+$/ {print dev}
      ') || return 1
      [[ "$interface" =~ ^utun[0-9]+$ ]] || return 1
      echo "$source $interface $peer"
    }

    if ! binding=$(tailnet); then
      log "not starting: no tailnet path to $host"
      exit 0
    fi
    read -r GARIMPO_TS_LOCAL GARIMPO_TS_INTERFACE peer <<< "$binding"
    export GARIMPO_TS_LOCAL GARIMPO_TS_INTERFACE
    ${pkgs.lib.getExe worker} "''${args[@]}" --server "http://$peer:''${host##*:}" &
    pid=$!
    stop() {
      log "stopping: $1"
      kill -TERM "$pid" 2>/dev/null || true
      wait "$pid" || true
      exit 0
    }
    trap 'stop "received a signal"' TERM INT
    log "started"
    # A busy Mac can miss the 20-second limit on one lookup, and stopping kills
    # the running job. With 5 seconds, five in a row missed it (2026-12-25).
    # The worker's sockets stay bound to the old path meanwhile.
    misses=0 max_misses=5
    while kill -0 "$pid" 2>/dev/null; do
      sleep "$interval"
      # Stopping kills the running job, so past the disk limit to start, go on up
      # to the higher one to stop.
      if ! GARIMPO_GATE_MODE=running "$gate"; then
        log_gate "stopping"
        stop "availability gate closed"
      fi
      if current=$(tailnet); then
        misses=0
        [[ "$current" == "$binding" ]] || stop "tailnet path changed from $binding to $current"
      else
        misses=$((misses + 1))
        log "tailnet lookup failed ($misses of $max_misses)"
        (( misses < max_misses )) || stop "no tailnet path to $host"
      fi
    done
    status=0
    wait "$pid" || status=$?
    log "worker exited with status $status"
    exit "$status"
  '';
}
