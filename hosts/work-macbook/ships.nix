# A second account on this Mac, for lune ships of the personal projects. The
# personal machines reach it with `lune ssh ships@<address>`.
#
# An account of its own keeps the two sets of logins apart: Claude Code, Codex,
# agy and gh each keep one login per account, so what runs here uses the ones
# made in this account and never those of lorenzo's. lune runs one luned per
# account too. It is not an admin and can't read lorenzo's home.
#
# Nobody logs in to it at the screen, so it has no open keychain. The logins
# are made over ssh and kept in files in its home.
{
  config,
  lib,
  pkgs,
  ...
}: let
  name = "ships";
  id = 550;
  home = "/Users/${name}";
  asShips = "/usr/bin/sudo -u ${name} --set-home";

  # Copied on every switch, not linked as in lorenzo's home: this account has no
  # checkout of the repository, and Claude Code and luned write to some of them.
  # Not .codex/config.toml, which is full of paths in lorenzo's home.
  dotfiles = [
    ".agents"
    ".cargo/config.toml"
    ".claude/commands"
    ".claude/settings.json"
    ".claude/skills"
    ".claude/themes/gruvbox.json"
    ".config/wt"
    ".gemini/config/config.json"
  ];

  # /etc/gitconfig signs with lorenzo's key, which this account can't read.
  gitconfig = pkgs.writeText "ships-gitconfig" ''
    [user]
    signingKey = ${home}/.ssh/id_ed25519.pub
  '';

  # Projects that take one landing turn with the desktop and the personal MacBook,
  # so only one pull request of each runs its landing CI. Both of those list the
  # same ones by hand in ~/.config/lune/config.toml: a machine that doesn't lands
  # without waiting for the others.
  sharedTurns = ["palheiro" "garimpo" "lune" "despesas" "homelab" "elo" "serialmint" "mutirao" "scaffold" "pitaco"];

  # Room for one ship of each project, a second one in a few of them, and stuck ships, which keep their place.
  # Raise it when a project is added: at the limit, a project waits without a ship.
  luneConfig = pkgs.writeText "ships-lune-config.toml" ''
    [flows.default]
    stages = ["implement", { label = "review", skills = ["thermo-nuclear-review", "tigerstyle", "make-illegal-states-unrepresentable"] }, "land"]
    step_timeout_secs = 14400
    step_idle_secs = 3600
    rebase_attempts_max = 10

    [running_flows]
    machine_max = 16
    project_max = 4

    [landing]
    shared_turns = [${lib.concatMapStringsSep ", " (repo: "\"lorenzolfm/${repo}\"") sharedTurns}]
  '';

  setUp = pkgs.writeShellScript "set-up-ships" ''
    set -eu
    export PATH=${lib.makeBinPath [pkgs.coreutils pkgs.openssh pkgs.rsync]}
    umask 077
    cd ${../../home}
    rsync -rlR --chmod=u+w ${lib.escapeShellArgs dotfiles} "$HOME/"
    install -D -m 0600 ${gitconfig} "$HOME/.gitconfig"
    install -D -m 0600 ${luneConfig} "$HOME/.config/lune/config.toml"
    # No passphrase: nobody is there to type it.
    if [ ! -e "$HOME/.ssh/id_ed25519" ]; then
      mkdir -p "$HOME/.ssh"
      ssh-keygen -q -t ed25519 -N "" -C ${name}@work-macbook -f "$HOME/.ssh/id_ed25519"
    fi
  '';
in {
  users = {
    knownUsers = [name];
    knownGroups = [name];
    # Not staff, the default: every home is readable by it.
    groups.${name} = {
      gid = id;
      description = "lune ships";
    };
    users.${name} = {
      uid = id;
      gid = id;
      description = "lune ships";
      inherit home;
      createHome = true;
      shell = pkgs.fish;
      openssh.authorizedKeys.keys = [
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOKP7Z6l0U3ZQbmfyj6yAD62F16A/gkULyiOlG0fcEEL lorenzo@lorenzo-pc"
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAID/67UYdIgV7PwpayA/4Ogc7u84q8FQ5AKrLLRX7q3zT lorenzo@lorenzo-mac"
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDpDOjBNL1Xy1VTmKQ5prOuXqEVFBBAQYzmw09D7CUby lorenzo@work-macbook"
      ];
    };
  };

  # The cleanup in ../darwin only looks in lorenzo's home. Another interval, as
  # a run that finds the other's lock held does nothing.
  launchd.daemons.disk-cleanup-ships.serviceConfig = {
    ProgramArguments =
      map (arg:
        if arg == config.system.primaryUser
        then name
        else arg)
      config.launchd.daemons.disk-cleanup.serviceConfig.ProgramArguments;
    StartInterval = 420;
    LowPriorityIO = true;
    LowPriorityBackgroundIO = true;
    Nice = 10;
    ProcessType = "Background";
    StandardOutPath = "/var/log/disk-cleanup.log";
    StandardErrorPath = "/var/log/disk-cleanup.log";
  };

  system.activationScripts.postActivation.text = lib.mkAfter ''
    # Remote Login lets in admins only, unless this group names the account.
    if /usr/bin/dscl . -read /Groups/com.apple.access_ssh >/dev/null 2>&1; then
      /usr/sbin/dseditgroup -o edit -a ${name} -t user com.apple.access_ssh
    fi
    chmod o-rwx ${config.users.users.${config.system.primaryUser}.home}
    chmod 0700 ${home}
    ${asShips} ${setUp} || echo "warning: the ${name} account is not fully set up" >&2

    # On the charger, stay awake for the ships. The display still sleeps and
    # locks. Closing the lid without an external display still sleeps the Mac.
    /usr/bin/pmset -c sleep 0
  '';
}
