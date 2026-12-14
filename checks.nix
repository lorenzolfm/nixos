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
  # An entry under another is a link inside a directory that is already a link
  # into the checkout; a repeated one is dropped by listToAttrs without a word.
  # Both are O(n^2) over the entries, a few dozen.
  repeated = lib.filter (path: lib.count (other: other == path) linked > 1) (lib.unique linked);
  nested = lib.filter (path: lib.any (other: lib.hasPrefix "${other}/" path) linked) linked;
  # Nix normalises a path before pathExists sees it, so ".", "..", "../hosts",
  # "a/./b", "a//b" and "a/" would all pass as entries in home/.
  malformed = lib.filter (path:
    builtins.match "[^/]+(/[^/]+)*" path
    == null
    || lib.any (part: part == "." || part == "..") (lib.splitString "/" path))
  linked;

  # Every JSON file Home Manager links. The installed skills are upstream's.
  jsonFiles = lib.filter (file: lib.hasSuffix ".json" file && !lib.hasPrefix ".agents/skills/" file) homeFiles;

  # Local skills that live directly in home/.agents/skills/ rather than in an
  # upstream repo pinned by .skill-lock.json. Listed here so `skills` still
  # catches stray directories while letting local skills be edited freely.
  localSkills = [
    # Interim stand-in for lune's Talk view (lorenzolfm/lune#1172).
    "lune-talk"
  ];

  checkSkills = pkgs.writeShellApplication {
    name = "check-skills";
    runtimeInputs = [
      pkgs.git
      pkgs.jq
    ];
    text = ''
      skills_dir="$1"
      lock_file="$2"
      shift 2
      local_skills=("$@")

      failed=
      fail() {
        echo "$1" >&2
        failed=1
      }

      shopt -s dotglob nullglob
      installed=()
      declare -A installed_set=()
      for entry in "$skills_dir"/*; do
        if [ -d "$entry" ] && [ ! -L "$entry" ]; then
          name="''${entry##*/}"
          installed+=("$name")
          installed_set["$name"]=1
        fi
      done

      locked_out="$(jq -r '.skills | keys[]' "$lock_file")"
      locked=()
      declare -A locked_set=()
      if [ -n "$locked_out" ]; then
        mapfile -t locked <<<"$locked_out"
        for name in "''${locked[@]}"; do
          if [ -z "$name" ]; then
            fail "home/.agents/.skill-lock.json contains an empty skill name."
            continue
          fi
          locked_set["$name"]=1
        done
      fi

      local_unique=()
      declare -A local_set=()
      for name in "''${local_skills[@]}"; do
        if [ -z "$name" ]; then
          fail "localSkills contains an empty skill name."
          continue
        fi
        if [ -n "''${local_set[$name]:-}" ]; then
          fail "localSkills lists $name more than once."
        else
          local_set["$name"]=1
          local_unique+=("$name")
        fi
      done

      for name in "''${installed[@]}"; do
        if [ -z "''${locked_set[$name]:-}" ] && [ -z "''${local_set[$name]:-}" ]; then
          fail "$name is not in home/.agents/.skill-lock.json. Publish it to lorenzolfm/skills and install it with \`skills add\`, or list it in localSkills in checks.nix if it stays local."
        fi
      done

      for name in "''${locked[@]}"; do
        if [ -n "$name" ] && [ -z "''${installed_set[$name]:-}" ]; then
          fail "$name is in home/.agents/.skill-lock.json but not installed."
        fi
      done

      for name in "''${local_unique[@]}"; do
        if [ -z "''${installed_set[$name]:-}" ]; then
          fail "$name is in localSkills but not installed."
        fi
        if [ -n "''${locked_set[$name]:-}" ]; then
          fail "$name is in both localSkills and home/.agents/.skill-lock.json. Remove it from localSkills."
        fi
      done

      to_hash=()
      for name in "''${installed[@]}"; do
        if [ -n "''${locked_set[$name]:-}" ]; then
          to_hash+=("$name")
        fi
      done

      if [ "''${#to_hash[@]}" -gt 0 ]; then
        git_dir="$(mktemp -d)"
        trap 'rm -rf "$git_dir"' EXIT
        GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null \
          GIT_DIR="$git_dir" GIT_WORK_TREE="$skills_dir" git init --quiet
        GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null \
          GIT_DIR="$git_dir" GIT_WORK_TREE="$skills_dir" git add --all --force
        tree="$(GIT_DIR="$git_dir" git write-tree)"

        for name in "''${to_hash[@]}"; do
          hash="$(jq -r --arg name "$name" '.skills[$name].skillFolderHash | if type == "string" then . else "" end' "$lock_file")"
          # An empty or malformed hash would otherwise make a naive comparison
          # silently pass or misreport the problem.
          if [[ ! "$hash" =~ ^[0-9a-f]{40}$ ]]; then
            fail "home/.agents/.skill-lock.json: $name has skillFolderHash '$hash', not a git tree hash."
            continue
          fi
          actual="$(GIT_DIR="$git_dir" git rev-parse --verify --quiet "$tree:$name" || true)"
          if [ "$actual" != "$hash" ]; then
            fail "$name differs from the version the lock file pins. Publish the edit upstream, or revert it."
          fi
        done
      fi

      [ -z "$failed" ]
    '';
  };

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
      ${lib.concatMapStrings (path: fail "hosts/common/home-links.nix lists '${path}', which is not a plain relative path.") malformed}
      ${lib.concatMapStrings (path: fail "hosts/common/home-links.nix links ${path}, which is not in home/.")
        (lib.filter (path: !builtins.pathExists (./home + "/${path}")) linked)}
      ${lib.concatMapStrings (path: fail "hosts/common/home-links.nix lists ${path} more than once.") repeated}
      ${lib.concatMapStrings (path: fail "hosts/common/home-links.nix lists ${path}, which is inside another entry.") nested}
      [ -z "$failed" ]
    '';

    fish = gate "fish" [pkgs.fish] ''
      for file in $(find ${./home/.config/fish} -type f); do
        fish --no-execute "$file"
      done
    '';

    # waybar's config.jsonc may carry comments, which jq rejects, so it is listed
    # by hand; it has none today.
    json = gate "json" [pkgs.jq] ''
      jq empty \
        ${lib.escapeShellArgs (map (file: "${./home + "/${file}"}") jsonFiles)} \
        ${./home/.config/waybar/config.jsonc}
    '';

    # Every installed skill is either pinned byte for byte by the lock file (the
    # lock records each skill's git tree hash, so a local edit, which `skills
    # update` would silently overwrite, changes the hash) or explicitly listed in
    # localSkills above.
    skills = gate "skills" [checkSkills] ''
      check-skills ${./home/.agents/skills} ${./home/.agents/.skill-lock.json} ${lib.escapeShellArgs localSkills}
    '';

    skills-test = gate "skills-test" [checkSkills pkgs.git pkgs.jq] ''
      set -euo pipefail

      tree_hash() {
        local dir="$1"
        local g
        g="$(mktemp -d)"
        GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null \
          GIT_DIR="$g" GIT_WORK_TREE="$dir" git init --quiet
        GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null \
          GIT_DIR="$g" GIT_WORK_TREE="$dir" git add --all --force
        GIT_DIR="$g" git write-tree
        rm -rf "$g"
      }

      assert_passes() {
        local name="$1"
        shift
        local err
        err="$(mktemp)"
        if ! check-skills "$@" 2>"$err"; then
          echo "skills-test: expected $name to pass, got:" >&2
          cat "$err" >&2
          rm -f "$err"
          exit 1
        fi
        rm -f "$err"
      }

      assert_fails() {
        local name="$1"
        local expected="$2"
        shift 2
        local err
        err="$(mktemp)"
        if check-skills "$@" 2>"$err"; then
          echo "skills-test: expected $name to fail with '$expected', but it passed" >&2
          rm -f "$err"
          exit 1
        fi
        if ! grep -Fq -- "$expected" "$err"; then
          echo "skills-test: $name failed, but stderr did not contain '$expected':" >&2
          cat "$err" >&2
          rm -f "$err"
          exit 1
        fi
        rm -f "$err"
      }

      work="$TMPDIR/work"
      mkdir -p "$work/skills/pinned" "$work/skills/local-one"
      printf 'pinned skill\n' > "$work/skills/pinned/SKILL.md"
      printf 'local skill\n' > "$work/skills/local-one/SKILL.md"
      pinned_hash="$(tree_hash "$work/skills/pinned")"

      jq -n --arg h "$pinned_hash" '{version: 3, skills: {pinned: {skillFolderHash: $h}}}' > "$work/lock.json"

      # Locked + local passes, and editing the local skill still passes.
      assert_passes "locked-and-local" "$work/skills" "$work/lock.json" local-one
      printf 'edited local skill\n' > "$work/skills/local-one/SKILL.md"
      assert_passes "edited-local" "$work/skills" "$work/lock.json" local-one

      # Works when localSkills is empty.
      mkdir -p "$work/only-locked/pinned"
      printf 'pinned skill\n' > "$work/only-locked/pinned/SKILL.md"
      assert_passes "no-local-skills" "$work/only-locked" "$work/lock.json"

      # Unlisted directory fails.
      assert_fails "unlisted-skill" "local-one is not in home/.agents/.skill-lock.json" \
        "$work/skills" "$work/lock.json"

      # Locked skill missing from disk fails.
      mkdir -p "$work/empty"
      assert_fails "missing-locked" "pinned is in home/.agents/.skill-lock.json but not installed" \
        "$work/empty" "$work/lock.json"

      # Stale localSkills entry fails.
      assert_fails "stale-local" "gone is in localSkills but not installed" \
        "$work/skills" "$work/lock.json" local-one gone

      # Overlap between localSkills and lock fails.
      assert_fails "overlap-local-locked" "pinned is in both localSkills and home/.agents/.skill-lock.json" \
        "$work/skills" "$work/lock.json" local-one pinned

      # Duplicate localSkills entry fails.
      assert_fails "duplicate-local" "localSkills lists local-one more than once" \
        "$work/skills" "$work/lock.json" local-one local-one

      # Modified locked skill fails hash check.
      printf 'tampered\n' > "$work/skills/pinned/SKILL.md"
      assert_fails "hash-mismatch" "pinned differs from the version the lock file pins" \
        "$work/skills" "$work/lock.json" local-one
      printf 'pinned skill\n' > "$work/skills/pinned/SKILL.md"

      # Malformed or empty skillFolderHash fails.
      jq -n '{version: 3, skills: {pinned: {skillFolderHash: ""}}}' > "$work/bad-lock.json"
      assert_fails "empty-hash" "not a git tree hash" \
        "$work/skills" "$work/bad-lock.json" local-one
      jq -n '{version: 3, skills: {pinned: {skillFolderHash: "not-a-hash"}}}' > "$work/bad-lock.json"
      assert_fails "malformed-hash" "not a git tree hash" \
        "$work/skills" "$work/bad-lock.json" local-one
    '';
  }
  // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
    hyprland = gate "hyprland" [pkgs.hyprland] ''
      Hyprland --verify-config --config ${./home/.config/hypr/hyprland.lua}
    '';
  }
