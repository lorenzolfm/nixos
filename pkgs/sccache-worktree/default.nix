# sccache as Cargo's rustc-wrapper, sharing a repo's own crates between its
# worktrees and compiling incrementally in the one called `main`.
#
# sccache keys a crate by its absolute paths unless SCCACHE_BASEDIRS names the
# directory to strip. The server reads that when it starts, but also from the
# environment of each compile, where it wins. So this wrapper names the worktree
# of the crate at hand, and a worktree made after the server started needs
# nothing else.
#
# It is called `sccache` because the cc crate wraps C compilers with
# RUSTC_WRAPPER only under that name. Anything but a rustc compile goes to
# sccache as is.
{
  lib,
  coreutils,
  findutils,
  git,
  gnugrep,
  sccache,
  writeShellApplication,
  cacheSize ? "40G",
}:
writeShellApplication {
  name = "sccache";
  text = ''
    sccache=${lib.getExe sccache}

    # Every entry of a 20G cache was used in the last 12 hours, so nothing
    # outlived a night (2026-12-20).
    export SCCACHE_CACHE_SIZE="''${SCCACHE_CACHE_SIZE:-${cacheSize}}"
    # Without this, sccache exits with an error under CARGO_INCREMENTAL=1.
    export SCCACHE_ALLOW_INCREMENTAL=1
    # Not unset, as the server would fall back to its own: those of whichever
    # compile started it.
    export SCCACHE_BASEDIRS=""

    case "''${1-}" in
      rustc | */rustc | clippy-driver | */clippy-driver) ;;
      *) exec "$sccache" "$@" ;;
    esac

    out_dir="" suffix="" lib="" proc_macro="" optimized="" incremental="" previous=""
    for arg in "$@"; do
      case "$previous $arg" in
        "--out-dir /"*) out_dir="$arg" ;;
        "--crate-type lib" | "--crate-type rlib") lib=1 ;;
        "--crate-type proc-macro") proc_macro=1 ;;
        "-C opt-level=0") ;;
        "-C opt-level="*) optimized=1 ;;
        "-C incremental="*) incremental=1 ;;
        "-C extra-filename="*) suffix="''${arg#*=}" ;;
      esac
      previous="$arg"
    done

    # The closest directory at or above $out_dir that holds $1, or nothing.
    above_out_dir() {
      local dir="$out_dir"
      while [[ -n "$dir" && ! -e "$dir/$1" ]]; do dir="''${dir%/*}"; done
      printf '%s' "$dir"
    }

    # From --out-dir, as a dependency compiles in its own source directory, and a
    # Git dependency's has a .git too.
    root="$(above_out_dir .git)"
    # Nor does a hidden worktree share, as holds_sibling_path ignores its paths.
    if [[ -z "$root" || "''${root##*/}" == .* || -z "''${CARGO_CRATE_NAME-}" ]]; then
      exec "$sccache" "$@"
    fi

    member=""
    [[ "''${CARGO_MANIFEST_DIR-}/" != "$root"/* ]] || member=1

    export SCCACHE_BASEDIRS="$root"
    # A crate that reads these with env! is cached once per worktree: it can open
    # files there, and must not open another worktree's.
    export SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS=CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH

    # A digest of the names and contents of the files the crate's build script
    # watches, or a failure if that is unknown.
    watched_files() {
      local output="''${OUT_DIR%/*}/run/stdout" line paths=() files
      # Where Cargo kept it before build directories had one directory per crate.
      [[ -e "$output" ]] || output="''${OUT_DIR%/*}/output"
      [[ -e "$output" ]] || return 1
      while IFS= read -r line; do
        case "$line" in
          cargo:rerun-if-changed=* | cargo::rerun-if-changed=*) paths+=("''${line#*=}") ;;
        esac
      done < "$output"
      # Cargo then watches the whole package, which can hold target/.
      [[ "''${#paths[@]}" -gt 0 ]] || return 1
      # shellcheck disable=SC2185 # find takes the paths from its input
      files="$(
        cd "$CARGO_MANIFEST_DIR" &&
          printf '%s\0' "''${paths[@]}" |
          ${findutils}/bin/find -L -files0-from - -type f -print0 |
          LC_ALL=C ${coreutils}/bin/sort -z |
          ${findutils}/bin/xargs -0 -r ${coreutils}/bin/sha256sum
      )" || return 1
      ${coreutils}/bin/sha256sum <<< "''${files//"$root/"/}"
    }

    shareable=""
    if [[ -n "$member" || -n "''${OUT_DIR-}" ]] && [[ -n "$lib$proc_macro" ]]; then
      # Otherwise every crate holds the path of the worktree that compiled it, and
      # a backtrace in this one would name files in that one. sccache never caches
      # a procedural macro, but its metadata is in the key of the crates using it.
      set -- "$@" "--remap-path-prefix=$root=."
      # Share between siblings only, as holds_sibling_path can tell no other path
      # from an innocent one. sccache keys a crate by every CARGO_ variable.
      export CARGO_SCCACHE_SIBLINGS="''${root%/*}"
      shareable="$lib"
      # A procedural macro can read a directory, as embed_migrations! does. The key
      # has the contents of the files rustc then opened, but not their names, and
      # sccache remembers which they were, so it misses an added one. Without this,
      # a worktree could get the migrations of another.
      if [[ -n "$member" && -n "$lib" && -n "''${OUT_DIR-}" ]]; then
        if watched="$(watched_files 2> /dev/null)"; then
          export CARGO_SCCACHE_WATCHED="$watched"
        else
          export SCCACHE_BASEDIRS=""
          shareable=""
        fi
      fi
    fi

    cargo_incremental="''${CARGO_INCREMENTAL-}"
    # sccache keys every crate by it, dependencies included. rustc ignores it.
    unset CARGO_INCREMENTAL

    if [[ -n "$incremental" ]]; then
      exec "$sccache" "$@"
    fi

    # Not a procedural macro: compiled incrementally it has another hash, which is in
    # the key of the crates using it, and other worktrees would miss them all.
    if [[ -n "$member" && -z "$optimized" && -z "$proc_macro" && "$cargo_incremental" != 0 && "''${root##*/}" == main ]]; then
      # At a commit, also cache the crate: other worktrees start from there. Not
      # after an edit, where computing the key takes longer than compiling.
      # Recache, because a hit would leave the incremental directory behind.
      if [[ -n "$shareable" ]] && changes="$(${lib.getExe git} --no-optional-locks -C "$root" status --porcelain --untracked-files=no)" && [[ -z "$changes" ]]; then
        export SCCACHE_ALLOW_INCREMENTAL=cache SCCACHE_RECACHE=1
      fi
      target="$(above_out_dir CACHEDIR.TAG)"
      exec "$sccache" "$@" -C "incremental=''${target:-$out_dir}/debug/incremental"
    fi

    if [[ -z "$shareable" ]]; then
      exec "$sccache" "$@"
    fi

    # Whether the compiled crate holds a path in a sibling of this worktree. That
    # catches what the variables above miss: OUT_DIR kept as a string, and paths
    # from procedural macros and build scripts. Hidden siblings do not count, as
    # ~/.cargo is one to a repo in $HOME.
    holds_sibling_path() {
      local file files=() status=0
      for file in "$out_dir/lib$CARGO_CRATE_NAME$suffix".{rmeta,rlib}; do
        [[ ! -e "$file" ]] || files+=("$file")
      done
      # No crate to search, or a failed search, counts as a path.
      [[ "''${#files[@]}" -gt 0 ]] || return 0
      LC_ALL=C ${lib.getExe gnugrep} -qaP "\Q''${root%/*}/\E(?!\.|\Q''${root##*/}/\E)" "''${files[@]}" || status=$?
      [[ "$status" != 1 ]]
    }

    # Compiles through sccache, and passes on what rustc printed unless the result
    # is unusable. Cargo starts the crates using this one at the line naming its
    # .rmeta, which sccache prints while rustc still generates code. By then the
    # .rmeta is there, and after a hit the .rlib too, so both can be searched.
    compile() {
      local line lines=() usable="" status=0
      while IFS= read -r line || [[ -n "$line" ]]; do
        lines+=("$line")
        if [[ -z "$usable" && "$line" == *'"artifact":"'*'.rmeta"'* ]] && ! holds_sibling_path; then
          usable=1
        fi
        if [[ -n "$usable" ]]; then
          printf '%s\n' "''${lines[@]}" >&2
          lines=()
        fi
      done < <("$sccache" "$@" 2>&1)
      wait "$!" || status=$?
      if [[ -z "$usable" ]]; then
        if [[ "$status" == 0 ]] && holds_sibling_path; then return 1; fi
        if [[ "$status" != 0 && -n "$probing" ]]; then return 1; fi
      fi
      [[ "''${#lines[@]}" == 0 ]] || printf '%s\n' "''${lines[@]}" >&2
      exit "$status"
    }

    if [[ -n "$member" && -z "$optimized" ]]; then
      # What `main` cached has a key of its own, as incremental output differs.
      # rustc cannot create this incremental directory, so on a miss it stops
      # before compiling. The compile below needs the same environment, as sccache
      # remembers the key's inputs by it.
      export SCCACHE_ALLOW_INCREMENTAL=cache
      probing=1
      compile "$@" -C incremental=/dev/null/probe || true
    fi
    probing=""
    compile "$@" || true
    SCCACHE_BASEDIRS="" exec "$sccache" "$@"
  '';
}
