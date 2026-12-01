{
  config,
  pkgs,
  lune,
  ...
}:
# `lune tray`: the moon in the menu bar, with the count of agents and commands
# waiting on me. The tray starts luned when none runs, and that luned and its
# agents keep the tray's environment, so it needs the PATH a shell has: under
# launchd alone it finds neither git nor the agents.
let
  user = config.system.primaryUser;
  # The shell's PATH: Homebrew's bin first, then systemPath, whose $HOME and
  # $USER launchd would not expand.
  path = [
    "/opt/homebrew/bin"
    (builtins.replaceStrings ["$HOME" "$USER"] [config.users.users.${user}.home user]
      config.environment.systemPath)
  ];
in {
  launchd.user.agents.lune-tray = {
    inherit path;
    serviceConfig = {
      ProgramArguments = ["${lune.packages.${pkgs.stdenv.hostPlatform.system}.luned}/bin/lune" "tray"];
      RunAtLoad = true;
      # Restarts it when it fails, but not after "Quit the tray".
      KeepAlive.SuccessfulExit = false;
      # The menu bar needs the window server, which only a GUI login has.
      LimitLoadToSessionType = "Aqua";
      ProcessType = "Interactive";
    };
  };
}
