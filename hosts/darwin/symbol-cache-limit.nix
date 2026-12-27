{
  pkgs,
  cache ? "/System/Library/Caches/com.apple.coresymbolicationd",
  maxKib ? 10 * 1024 * 1024,
  killall ? "/usr/bin/killall",
}:
pkgs.writeShellApplication {
  name = "symbol-cache-limit";
  runtimeInputs = [pkgs.coreutils pkgs.findutils];
  text = ''
    cache=${cache}
    log() {
      echo "$(date '+%F %T') symbol-cache-limit: $1"
    }

    [[ -d "$cache" && ! -L "$cache" ]] || exit 0
    # The file is sparse, so count what it takes on the disk.
    used=$(du -skx "$cache" | cut -f1)
    (( used > ${toString maxKib} )) || exit 0

    # It holds the file open, which would keep the space taken. launchd starts
    # it again when something needs it.
    ${killall} coresymbolicationd 2> /dev/null || true
    find "$cache" -xdev -mindepth 1 -delete
    log "emptied the debug symbol cache ($(( used / 1024 )) MiB)"
  '';
}
