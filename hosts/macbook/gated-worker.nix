# The pinned module passes gate flags the CLI doesn't yet accept. Reuse
# its gate while running. SIGTERM releases the lease and launchd retries.
{
  pkgs,
  worker,
  tailscale,
  ifconfig ? "/sbin/ifconfig",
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
    "$gate" || exit 0

    # Use the local daemon's peer map, never network DNS. Match the tunnel
    # by its own address so another VPN's utun cannot be selected by order.
    host=''${server#http://}
    tailnet() {
      local addresses source peer interface
      addresses=$(timeout 5 ${pkgs.lib.getExe tailscale} status --json |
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

    binding=$(tailnet) || exit 0
    read -r GARIMPO_TS_LOCAL GARIMPO_TS_INTERFACE peer <<< "$binding"
    export GARIMPO_TS_LOCAL GARIMPO_TS_INTERFACE
    ${pkgs.lib.getExe worker} "''${args[@]}" --server "http://$peer:''${host##*:}" &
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
      [[ "$(tailnet)" == "$binding" ]] || stop
    done
    wait "$pid"
  '';
}
