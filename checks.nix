# The gates `nix flake check` runs: one derivation per gate, so a failure in
# one does not hide the others. CI runs these plus the ones that need the
# network (.github/workflows/check.yml). The flake sees only the files git
# tracks, so `git add` a new file before checking it.
{
  pkgs,
  formatting,
}: let
  inherit (pkgs) lib;

  links = import ./hosts/common/home-links.nix;
  linked = links.common ++ links.linux ++ links.darwin;
  homeFiles = map (lib.removePrefix "${toString ./home}/") (map toString (lib.filesystem.listFilesRecursive ./home));
  isLinked = file: lib.any (path: file == path || lib.hasPrefix "${path}/" file) linked;

  lock = (lib.importJSON ./home/.agents/.skill-lock.json).skills;
  locked = lib.attrNames lock;
  installed = lib.attrNames (lib.filterAttrs (_: type: type == "directory") (builtins.readDir ./home/.agents/skills));

  # A gate passes when its script exits 0.
  gate = name: tools: script:
    pkgs.runCommand name {nativeBuildInputs = tools;} ''
      export HOME=$TMPDIR XDG_RUNTIME_DIR=$TMPDIR
      ${script}
      touch $out
    '';

  fail = message: ''
    echo ${lib.escapeShellArg message} >&2
    failed=1
  '';
in
  {
    inherit formatting;

    # Stow linked everything under home/; Home Manager links only what
    # hosts/common/home-links.nix lists.
    home-links = gate "home-links" [] ''
      failed=
      ${lib.concatMapStrings (file: fail "home/${file} is not linked into $HOME. Add it, or a directory above it, to hosts/common/home-links.nix.")
        (lib.filter (file: !isLinked file) homeFiles)}
      ${lib.concatMapStrings (path: fail "hosts/common/home-links.nix links ${path}, which is not in home/.")
        (lib.filter (path: !builtins.pathExists (./home + "/${path}")) linked)}
      [ -z "$failed" ]
    '';

    fish = gate "fish" [pkgs.fish] ''
      for file in $(find ${./home/.config/fish} -type f); do
        fish --no-execute "$file"
      done
    '';

    json = gate "json" [pkgs.jq] ''
      jq empty \
        ${./home/.claude/settings.json} \
        ${./home/.agents/.skill-lock.json} \
        ${./home/.config/hypr/.luarc.json} \
        ${./home/.config/nvim/lazy-lock.json} \
        ${./home/.config/waybar/config.jsonc}
    '';

    zellij = gate "zellij" [pkgs.zellij] ''
      zellij --config ${./home/.config/zellij/config.kdl} setup --check
    '';

    # Every installed skill is one the lock file pins, byte for byte: the lock records
    # each skill's git tree hash, so a local edit, which `skills update` would silently
    # overwrite, changes the hash.
    skills = gate "skills" [pkgs.git] ''
      failed=
      ${lib.concatMapStrings (name: fail "${name} is not in home/.agents/.skill-lock.json. Publish it to lorenzolfm/skills and install it with `skills add`.")
        (lib.subtractLists locked installed)}
      ${lib.concatMapStrings (name: fail "${name} is in home/.agents/.skill-lock.json but not installed.")
        (lib.subtractLists installed locked)}

      export GIT_DIR=$TMPDIR/git GIT_WORK_TREE=${./home/.agents/skills}
      git init --quiet
      git add --all --force
      tree=$(git write-tree)
      ${lib.concatMapStrings (name: ''
          if [ "$(git rev-parse "$tree:${name}")" != ${lock.${name}.skillFolderHash} ]; then
            ${fail "${name} differs from the version the lock file pins. Publish the edit upstream, or revert it."}
          fi
        '')
        (lib.intersectLists installed locked)}

      [ -z "$failed" ]
    '';
  }
  // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
    hyprland = gate "hyprland" [pkgs.hyprland] ''
      Hyprland --verify-config --config ${./home/.config/hypr/hyprland.lua}
    '';
  }
