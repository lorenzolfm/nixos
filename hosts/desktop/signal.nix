{
  lib,
  pkgs,
  ...
}: let
  signalReceive = pkgs.writeShellApplication {
    name = "signal-receive";
    runtimeInputs = with pkgs; [
      coreutils
      jq
      signal-cli
    ];
    text = ''
      umask 077
      state="''${XDG_STATE_HOME:-$HOME/.local/state}/signal-cli"
      log="$state/messages.jsonl"
      mkdir -p "$state"

      status=0
      signal-cli --output json receive \
        --ignore-attachments --ignore-avatars --ignore-stickers --ignore-stories \
        >>"$log" || status=$?

      jq --raw-input --compact-output '
        fromjson?
        | .envelope as $envelope
        | ($envelope.dataMessage // $envelope.editMessage.dataMessage // $envelope.syncMessage.sentMessage) as $message
        | select($message != null or $envelope.syncMessage.readMessages != null)
        | select($message.viewOnce != true)
        | ($envelope.timestamp / 1000) as $sent
        | select($sent > now - 14 * 86400)
        | select(($message.expiresInSeconds // 0) == 0 or $sent + $message.expiresInSeconds > now)
      ' "$log" >"$log.new"
      mv "$log.new" "$log"

      exit "$status"
    '';
  };
in {
  environment.systemPackages = [pkgs.signal-cli];

  systemd.user = {
    services.signal-receive = {
      description = "Fetch new Signal messages";
      unitConfig.ConditionPathExists = "%h/.local/share/signal-cli/data/accounts.json";
      serviceConfig = {
        Type = "oneshot";
        ExecStart = lib.getExe signalReceive;
        TimeoutStartSec = "5m";
      };
    };

    timers.signal-receive = {
      description = "Fetch new Signal messages every 15 minutes";
      wantedBy = ["timers.target"];
      timerConfig = {
        OnStartupSec = "2m";
        OnUnitActiveSec = "15m";
      };
    };
  };
}
