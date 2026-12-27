# The gates `nix flake check` runs: one derivation per gate, so a failure in
# one does not hide the others. CI runs these plus the ones that need the
# network (.github/workflows/check.yml). The flake sees only the files git
# tracks, so `git add` a new file before checking it.
{
  pkgs,
  formatting,
  garimpo,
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
  malformed =
    lib.filter (path:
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
    # Asks garimpo CI through its MCP server; /garimpo in Claude, Codex and agy.
    "garimpo"
  ];

  checkSkills = pkgs.writeShellApplication {
    name = "check-skills";
    runtimeInputs = [
      pkgs.coreutils
      pkgs.git
      pkgs.jq
    ];
    text = ''
      if [ "$#" -lt 2 ]; then
        printf '%s\n' "usage: check-skills <skills-dir> <lock-file> [local-skill ...]" >&2
        exit 2
      fi

      skills_dir="$1"
      lock_file="$2"
      shift 2
      local_skills=("$@")

      if [ ! -d "$skills_dir" ]; then
        printf '%s\n' "check-skills: skills directory does not exist or is not a directory: $skills_dir" >&2
        exit 1
      fi
      if [ ! -f "$lock_file" ]; then
        printf '%s\n' "check-skills: lock file does not exist or is not a regular file: $lock_file" >&2
        exit 1
      fi

      failed=
      fail() {
        printf '%s\n' "$1" >&2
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

      # Parse .skill-lock.json once at the boundary into NUL-delimited
      # (name, skillFolderHash) pairs so empty keys and unusual names survive.
      lock_entries=()
      mapfile -d "" -t lock_entries < <(
        jq -j '
          if (type == "object") and (.skills | type == "object") then
            .skills | to_entries[] |
              if (.key | contains("\u0000")) then
                error("home/.agents/.skill-lock.json contains a skill name with a NUL byte.")
              else
                .key, "\u0000",
                (if (.value | type == "object")
                    and (.value.skillFolderHash | type == "string")
                    and (.value.skillFolderHash | contains("\u0000") | not)
                  then .value.skillFolderHash
                  else ""
                end),
                "\u0000"
              end
          else
            error("home/.agents/.skill-lock.json must be a JSON object with a .skills object.")
          end
        ' "$lock_file"
      )
      wait "$!"
      if [ "$(( ''${#lock_entries[@]} % 2 ))" -ne 0 ]; then
        printf '%s\n' "check-skills: internal error: odd number of parsed lock entries." >&2
        exit 1
      fi

      locked=()
      declare -A locked_set=()
      declare -A locked_hash=()
      for ((i = 0; i < ''${#lock_entries[@]}; i += 2)); do
        name="''${lock_entries[i]}"
        hash="''${lock_entries[i + 1]}"
        if [ -z "$name" ]; then
          fail "home/.agents/.skill-lock.json contains an empty skill name."
          continue
        fi
        locked+=("$name")
        locked_set["$name"]=1
        locked_hash["$name"]="$hash"
      done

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
        if [ -z "''${installed_set[$name]:-}" ]; then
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
        git_dir="$(realpath "$git_dir")"

        unset GIT_INDEX_FILE GIT_COMMON_DIR GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES
        export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null

        GIT_DIR="$git_dir" git init --quiet --bare
        GIT_DIR="$git_dir" GIT_WORK_TREE="." \
          git -C "$skills_dir" --literal-pathspecs add --all --force -- "''${to_hash[@]}"
        tree="$(GIT_DIR="$git_dir" git write-tree)"
        if [[ ! "$tree" =~ ^[0-9a-f]{40}$ ]]; then
          printf '%s\n' "check-skills: internal error: git write-tree returned '$tree', not a git tree hash." >&2
          exit 1
        fi

        for name in "''${to_hash[@]}"; do
          hash="''${locked_hash[$name]}"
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

    # Detect patch drift even on Linux and before the Mac has a pairing token.
    garimpo-worker-patch = pkgs.applyPatches {
      name = "garimpo-worker-patched";
      src = garimpo.packages.aarch64-darwin.garimpo-worker.src;
      patches = [./hosts/darwin/garimpo-worker.patch];
      patchFlags = ["-p1" "--fuzz=0"];
    };

    # Exercise the Mac's launch wrapper with a stand-in worker and no token.
    garimpo-gate = let
      available = pkgs.writeShellScript "available" ''
        [[ -f available ]] || exit 1
        [[ -f started ]] || exit 0
        # Past the limit to start, but not yet at the one to stop.
        if [[ -f nearly-full ]]; then
          echo >> nearly-full
          [[ "''${GARIMPO_GATE_MODE:-lease}" == running ]] && (( $(wc -l < nearly-full) < 5 ))
          exit
        fi
        # Stay open for more lookups than it takes to stop the worker.
        if [[ -f busy ]]; then (( $(wc -l < busy) < 8 )); exit; fi
        # Stay open long enough to see a brief outage end.
        if [[ -f flaky ]]; then (( $(wc -l < flaky) < 8 )); exit; fi
        [[ -f lose-network || -f move ]]
      '';
      tailscale = pkgs.writeShellApplication {
        name = "tailscale";
        text = ''
          [[ "$*" == "status --json" ]]
          if [[ -f started && -f lose-network ]]; then exit 1; fi
          if [[ -f started && -f move ]]; then exec sed 's/100.64.0.2/100.64.0.9/' status.json; fi
          # 124 is what `timeout` returns when it stops a lookup.
          if [[ ! -f started && -f slow-start ]]; then
            echo >> slow-start
            (( $(wc -l < slow-start) > 2 )) || exit 124
          fi
          if [[ -f started && -f busy ]]; then echo >> busy; exit 124; fi
          if [[ -f started && -f flaky ]]; then
            echo >> flaky
            if (( $(wc -l < flaky) <= 4 )); then exit 1; fi
          fi
          cat status.json
        '';
      };
      ifconfig = pkgs.writeShellScript "ifconfig" ''
        cat interfaces
      '';
      logger = pkgs.writeShellScript "logger" ''
        printf '%s\n' "$*" >> log
      '';
      worker = pkgs.writeShellApplication {
        name = "test-worker";
        text = ''
          trap 'touch stopped; exit 0' TERM
          [[ "$GARIMPO_TS_LOCAL" == 100.64.0.1 && "$GARIMPO_TS_INTERFACE" == utun5 ]]
          printf '%s\n' "$@" > arguments
          touch started
          while true; do sleep 0.05; done
        '';
      };
      wrapper = import ./hosts/darwin/gated-worker.nix {inherit pkgs worker tailscale ifconfig logger;};
    in
      gate "garimpo-gate" [pkgs.coreutils] ''
        args=(run --state-dir "Application Support" --token-file /run/secrets/example)
        launch() {
          timeout 10 ${lib.getExe wrapper} "''${args[@]}" \
            --server http://garimpo.example:50051 --gate-cmd ${available} --gate-interval-secs 0.05 --hysteresis-secs 600
        }
        echo '{"BackendState":"Running","Self":{"TailscaleIPs":["100.64.0.1"]},
          "Peer":{"key":{"DNSName":"garimpo.example.","Online":true,"TailscaleIPs":["100.64.0.2"]}}}' > online
        printf 'utun2: flags\n  inet 100.64.0.3\nen0: flags\n  inet 100.64.0.1\n' > interfaces
        cp online status.json
        touch available
        launch
        test ! -e started
        printf 'utun5: flags\n  inet 100.64.0.1 --> 100.64.0.1\n' >> interfaces
        for change in 's/Running/Stopped/' 's/garimpo/other/' 's/true/false/' 's/100.64.0.2/192.0.2.1/'; do
          sed "$change" online > status.json
          launch
          test ! -e started
        done
        cp online status.json
        rm available
        launch
        test ! -e started
        touch available
        launch
        test -e stopped
        printf '%s\n' "''${args[@]}" --server http://100.64.0.2:50051 | diff - arguments
        rm started stopped
        # One lookup failing is not a reason to stop; failing repeatedly is.
        rm log
        touch flaky
        launch
        test -e stopped
        test "$(wc -l < flaky)" -ge 8
        test "$(grep -c 'tailnet lookup failed' log)" -eq 4
        grep -q 'stopping: availability gate closed' log
        rm started stopped flaky log
        # The limit to start a worker doesn't stop one; the higher one does.
        touch nearly-full
        launch
        test -e stopped
        test "$(wc -l < nearly-full)" -eq 5
        grep -q 'stopping: availability gate closed' log
        rm started stopped nearly-full log
        # A lookup that takes too long says that the Mac is busy, not that the path is gone.
        touch busy
        launch
        test -e stopped
        test "$(wc -l < busy)" -ge 8
        test "$(grep -c 'tailnet lookup timed out' log)" -eq "$(wc -l < busy)"
        test "$(grep -c 'tailnet lookup failed' log)" -eq 0
        grep -q 'stopping: availability gate closed' log
        rm started stopped busy log
        # The same before the start: it tries three times.
        touch slow-start
        launch
        test -e stopped
        test "$(wc -l < slow-start)" -eq 3
        rm started stopped slow-start log
        touch lose-network
        launch
        test -e stopped
        test "$(grep -c 'tailnet lookup failed' log)" -eq 5
        grep -q 'stopping: no tailnet path to garimpo.example:50051' log
        rm started stopped lose-network log
        touch move
        launch
        test -e stopped
        grep -q 'stopping: tailnet path changed' log
        test "$(grep -c 'tailnet lookup failed' log)" -eq 0
      '';

    symbol-cache-limit = let
      limit = import ./hosts/darwin/symbol-cache-limit.nix {
        inherit pkgs;
        cache = "cache";
        maxKib = 1024;
        killall = pkgs.writeShellScript "killall" ''
          echo "$1" >> killed
          exit 1
        '';
      };
    in
      gate "symbol-cache-limit" [pkgs.coreutils] ''
        # No cache yet.
        ${lib.getExe limit}
        # Under the limit, whatever its apparent size, it stays.
        mkdir cache
        head -c 500K /dev/urandom > cache/data
        truncate -s 5M cache/data
        ${lib.getExe limit}
        test -e cache/data
        test ! -e killed
        # Over it, the content goes and the folder stays, even with no daemon to stop.
        head -c 2M /dev/urandom > cache/data
        ${lib.getExe limit} > log
        test -d cache
        test -z "$(ls -A cache)"
        test "$(cat killed)" = coresymbolicationd
        grep -q 'emptied the debug symbol cache' log
        # Never through a link.
        mkdir other
        head -c 2M /dev/urandom > other/data
        rmdir cache
        ln -s other cache
        ${lib.getExe limit}
        test -e other/data
      '';

    # The same wrapper on the work Mac, where the server is the end of a tunnel.
    garimpo-gate-tunnel = let
      wrapper = import ./hosts/darwin/gated-worker.nix {
        inherit pkgs;
        tailscale = null;
        logger = pkgs.writeShellScript "logger" ''
          printf '%s\n' "$*" >> log
        '';
        worker = pkgs.writeShellApplication {
          name = "test-worker";
          text = ''
            trap 'touch stopped; exit 0' TERM
            [[ "$GARIMPO_TS_LOCAL" == 127.0.0.1 && "$GARIMPO_TS_INTERFACE" == lo0 ]]
            printf '%s\n' "$@" > arguments
            touch started
            while true; do sleep 0.05; done
          '';
        };
      };
    in
      gate "garimpo-gate-tunnel" [pkgs.coreutils pkgs.socat] ''
        launch() {
          timeout 20 ${lib.getExe wrapper} run --server "http://$1:50151" \
            --gate-cmd ${pkgs.coreutils}/bin/true --gate-interval-secs 0.05 --hysteresis-secs 600
        }
        launch 127.0.0.1
        test ! -e started
        grep -q 'not starting: no tailnet path to 127.0.0.1:50151' log
        socat TCP-LISTEN:50151,bind=127.0.0.1,fork,reuseaddr /dev/null &
        tunnel=$!
        for _ in {1..100}; do (exec 3<> /dev/tcp/127.0.0.1/50151) 2> /dev/null && break; sleep 0.05; done
        launch localhost
        test ! -e started
        (while [ ! -e started ]; do sleep 0.05; done; kill "$tunnel") &
        launch 127.0.0.1
        test -e stopped
        printf '%s\n' run --server http://127.0.0.1:50151 | diff - arguments
        grep -q 'stopping: no tailnet path to 127.0.0.1:50151' log
      '';

    # The work Mac may only make worker calls: Garimpo's port has no login.
    garimpo-worker-calls = let
      conf = import ./hosts/desktop/worker-calls.nix {
        inherit pkgs;
        socket = "/tmp/worker-calls";
        server = "127.0.0.1:1";
      };
    in
      gate "garimpo-worker-calls" [pkgs.nginx pkgs.curl] ''
        nginx -e stderr -c ${conf} &
        for _ in {1..100}; do [ -S /tmp/worker-calls ] && break; sleep 0.05; done
        status() {
          curl -sS -o /dev/null -w '%{http_code}' --path-as-is --http2-prior-knowledge \
            --unix-socket /tmp/worker-calls -X POST -H 'content-type: application/grpc' "http://garimpo$1"
        }
        # 502: passed on, to a server that isn't there.
        test "$(status /garimpo.v1.WorkerService/LeaseJob)" = 502
        for path in / /garimpo.v1.ControlService/TriggerRun /garimpo.admin.v1.AdminService/SignIn \
          /garimpo.v1.WorkerServices/Pair /GARIMPO.V1.WORKERSERVICE/Pair \
          /garimpo.v1.WorkerService/../garimpo.v1.ControlService/TriggerRun \
          /garimpo.v1.WorkerService/%2e%2e/garimpo.v1.ControlService/TriggerRun; do
          test "$(status "$path")" = 403
        done
      '';

    # Its build runs its tests. CI also builds this one on macOS, where the
    # package reads the processes in another way.
    disk-cleanup = pkgs.callPackage ./pkgs/disk-cleanup {};

    sccache-worktree = import ./pkgs/sccache-worktree/test.nix {inherit pkgs gate;};

    strip-ai-attribution = import ./pkgs/strip-ai-attribution/test.nix {inherit pkgs gate;};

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
        local git_dir
        git_dir="$(mktemp -d)"
        GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null \
          GIT_DIR="$git_dir" GIT_WORK_TREE="$dir" git init --quiet
        GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null \
          GIT_DIR="$git_dir" GIT_WORK_TREE="$dir" git add --all --force
        GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null \
          GIT_DIR="$git_dir" git write-tree
        rm -rf "$git_dir"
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
        if [ -s "$err" ]; then
          echo "skills-test: $name passed, but wrote unexpected stderr:" >&2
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
      jq -n '{version: 3, skills: {}}' > "$work/empty-lock.json"

      # Locked + local passes, editing the local skill still passes, and an
      # embedded .git inside a local skill does not interfere with hashing.
      assert_passes "locked-and-local" "$work/skills" "$work/lock.json" local-one
      printf 'edited local skill\n' > "$work/skills/local-one/SKILL.md"
      assert_passes "edited-local" "$work/skills" "$work/lock.json" local-one
      mkdir -p "$work/skills/local-one/.git"
      assert_passes "local-with-dotgit" "$work/skills" "$work/lock.json" local-one
      rm -rf "$work/skills/local-one/.git"

      # Works when localSkills is empty, and when .skills is empty (local-only).
      mkdir -p "$work/only-locked/pinned"
      printf 'pinned skill\n' > "$work/only-locked/pinned/SKILL.md"
      assert_passes "no-local-skills" "$work/only-locked" "$work/lock.json"

      mkdir -p "$work/only-local/local-one"
      printf 'local skill\n' > "$work/only-local/local-one/SKILL.md"
      assert_passes "only-local-skills" "$work/only-local" "$work/empty-lock.json" local-one

      # Boundary preconditions: missing args, missing skills dir, missing lock file.
      assert_fails "missing-args" "usage: check-skills" "$work/skills"
      assert_fails "missing-skills-dir" "does not exist or is not a directory" \
        "$work/does-not-exist" "$work/empty-lock.json"
      assert_fails "missing-lock-file" "does not exist or is not a regular file" \
        "$work/skills" "$work/does-not-exist.json"

      # Unlisted directory fails.
      assert_fails "unlisted-skill" "local-one is not in home/.agents/.skill-lock.json" \
        "$work/skills" "$work/lock.json"

      # Locked skill missing from disk (or replaced by a symlink) fails.
      mkdir -p "$work/empty"
      assert_fails "missing-locked" "pinned is in home/.agents/.skill-lock.json but not installed" \
        "$work/empty" "$work/lock.json"
      mkdir -p "$work/symlinked"
      ln -s "$work/skills/pinned" "$work/symlinked/pinned"
      assert_fails "symlinked-locked" "pinned is in home/.agents/.skill-lock.json but not installed" \
        "$work/symlinked" "$work/lock.json"

      # Stale, empty, overlapping, and duplicate localSkills entries fail.
      assert_fails "stale-local" "gone is in localSkills but not installed" \
        "$work/skills" "$work/lock.json" local-one gone
      assert_fails "empty-local" "localSkills contains an empty skill name" \
        "$work/skills" "$work/lock.json" local-one ""
      assert_fails "overlap-local-locked" "pinned is in both localSkills and home/.agents/.skill-lock.json" \
        "$work/skills" "$work/lock.json" local-one pinned
      assert_fails "duplicate-local" "localSkills lists local-one more than once" \
        "$work/skills" "$work/lock.json" local-one local-one

      # Modified or empty locked skill fails hash check.
      printf 'tampered\n' > "$work/skills/pinned/SKILL.md"
      assert_fails "hash-mismatch" "pinned differs from the version the lock file pins" \
        "$work/skills" "$work/lock.json" local-one
      printf 'pinned skill\n' > "$work/skills/pinned/SKILL.md"
      mkdir -p "$work/empty-pinned/pinned"
      assert_fails "empty-locked-dir" "pinned differs from the version the lock file pins" \
        "$work/empty-pinned" "$work/lock.json"

      # Malformed lock file shapes and skillFolderHash values fail cleanly.
      jq -n '{version: 3, skills: []}' > "$work/bad-lock.json"
      assert_fails "array-skills" "must be a JSON object with a .skills object" \
        "$work/empty" "$work/bad-lock.json"
      jq -n --arg h "$pinned_hash" '{version: 3, skills: {"": {skillFolderHash: $h}}}' > "$work/bad-lock.json"
      assert_fails "sole-empty-lock-key" "home/.agents/.skill-lock.json contains an empty skill name" \
        "$work/empty" "$work/bad-lock.json"
      jq -n '{version: 3, skills: {pinned: "not-an-object"}}' > "$work/bad-lock.json"
      assert_fails "non-object-entry" "not a git tree hash" \
        "$work/skills" "$work/bad-lock.json" local-one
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
  // lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "x86_64-linux") {
    desktop-oom = import ./hosts/desktop/oom-test.nix {inherit pkgs;};
    desktop-lune-boot = import ./hosts/desktop/lune-boot-test.nix {inherit pkgs;};
    desktop-keyring-prompt = import ./hosts/desktop/keyring-prompt-test.nix {inherit pkgs;};
  }
  // lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "x86_64-linux")
  (import ./hosts/desktop/garimpo-test.nix {inherit pkgs garimpo;})
