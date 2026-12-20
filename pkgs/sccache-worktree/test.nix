# Compiles one workspace in several worktrees through the wrapper, with a real
# Cargo, rustc and sccache server.
{
  pkgs,
  gate,
}: let
  sccache = pkgs.callPackage ./. {};

  # Every way a crate can hold the path of its worktree. `plain` holds none.
  workspace = pkgs.writeShellScript "workspace" ''
    set -euo pipefail
    member() {
      mkdir -p "$1/src"
      printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n%s\n' "$1" "''${2-}" > "$1/Cargo.toml"
      cat > "$1/src/''${3-lib}.rs"
    }
    printf '[workspace]\nresolver = "2"\nmembers = ["*"]\nexclude = [".git", "target"]\n' > Cargo.toml
    echo target > .gitignore

    member plain <<< 'pub fn number() -> u32 { 1 }
      pub fn location() -> &'"'"'static str { std::panic::Location::caller().file() }'
    member manifest <<< 'pub const DIR: &str = env!("CARGO_MANIFEST_DIR");'
    member optional <<< 'pub const DIR: Option<&str> = option_env!("CARGO_MANIFEST_PATH");'
    member macros $'[lib]\nproc-macro = true' <<< '
      #[proc_macro]
      pub fn dir(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
        format!("{:?}", std::env::var("CARGO_MANIFEST_DIR").unwrap()).parse().unwrap()
      }'
    member expanded $'[dependencies]\nmacros.path = "../macros"' <<< 'pub const DIR: &str = macros::dir!();'
    member generated <<< '
      include!(concat!(env!("OUT_DIR"), "/generated.rs"));
      pub const NUMBER: u32 = GENERATED;
      pub const DIR: &str = env!("OUT_DIR");
      pub const SET: &str = env!("SET_BY_BUILD_SCRIPT");'
    cat > generated/build.rs <<< '
      fn main() {
        let out = std::env::var("OUT_DIR").unwrap();
        std::fs::write(format!("{out}/generated.rs"), "const GENERATED: u32 = 1;").unwrap();
        println!("cargo::rustc-env=SET_BY_BUILD_SCRIPT={out}");
      }'
    # Only includes what its build script wrote, like most crates with one.
    member included <<< '
      include!(concat!(env!("OUT_DIR"), "/generated.rs"));
      pub const NUMBER: u32 = GENERATED;'
    cp generated/build.rs included/
    # Like rustversion: a procedural macro that includes what its build script wrote.
    member versions $'[lib]\nproc-macro = true' <<< '
      include!(concat!(env!("OUT_DIR"), "/generated.rs"));
      #[proc_macro]
      pub fn generated(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
        GENERATED.to_string().parse().unwrap()
      }'
    cp generated/build.rs versions/
    member versioned $'[dependencies]\nversions.path = "../versions"' <<< 'pub const NUMBER: u32 = versions::generated!();'
    member paths $'[dependencies]\nplain.path = "../plain"\nmanifest.path = "../manifest"\noptional.path = "../optional"\nexpanded.path = "../expanded"\ngenerated.path = "../generated"\nincluded.path = "../included"\nversioned.path = "../versioned"' main <<< '
      fn main() {
        assert_eq!(plain::number() + included::NUMBER + generated::NUMBER + versioned::NUMBER, 4);
        println!("{}", plain::location());
        println!("{}", manifest::DIR);
        println!("{}", optional::DIR.unwrap());
        println!("{}", expanded::DIR);
        println!("{}", generated::DIR);
        println!("{}", generated::SET);
      }'
    cargo generate-lockfile --offline
  '';
in
  gate "sccache-worktree" [sccache pkgs.cargo pkgs.git pkgs.jq pkgs.rustc pkgs.stdenv.cc] ''
    export RUSTC_WRAPPER=${pkgs.lib.getExe sccache}
    export SCCACHE_DIR=$TMPDIR/cache SCCACHE_SERVER_UDS=$TMPDIR/sccache.sock
    export CARGO_HOME=$TMPDIR/cargo CARGO_NET_OFFLINE=true
    install -D ${../../home/.cargo/config.toml} "$CARGO_HOME/config.toml"
    export GIT_CONFIG_GLOBAL=$TMPDIR/gitconfig
    git config --global user.name test
    git config --global user.email test@example.invalid
    trap 'sccache --stop-server > stop.log || true' EXIT

    repo=$TMPDIR/repo
    git init --quiet --bare "$repo/.bare"
    worktree() {
      git -C "$repo/.bare" worktree add --quiet --detach "$repo/$1" trunk
    }
    commit() {
      git -C "$1" add --all
      git -C "$1" commit --quiet --message change
      git -C "$1" branch --force trunk
    }
    git -C "$repo/.bare" worktree add --quiet --orphan -b first "$repo/first"
    (cd "$repo/first" && ${workspace})
    commit "$repo/first"

    # Runs Cargo in a worktree and counts its hits and misses.
    build() {
      local worktree=$1
      shift
      sccache --zero-stats > /dev/null
      (cd "$repo/$worktree" && cargo "$@" 2> "$TMPDIR/cargo.log") || { cat "$TMPDIR/cargo.log" >&2; exit 1; }
      stats=$(sccache --show-stats --stats-format json)
      hits=$(jq '[.stats.cache_hits.counts[]] | add // 0' <<< "$stats")
      misses=$(jq '[.stats.cache_misses.counts[]] | add // 0' <<< "$stats")
      echo "$worktree: cargo $*: $hits hits, $misses misses"
    }
    expect() {
      if ! [ "$@" ]; then
        echo "failed: $*" >&2
        sccache --show-stats >&2
        exit 1
      fi
    }
    # Every path a program prints is in the worktree it was built in.
    own_paths() {
      local worktree=$1 lines
      lines=$("$repo/$worktree/target/debug/paths")
      expect "$(wc -l <<< "$lines")" -eq 6
      expect "$(head -n 1 <<< "$lines")" = plain/src/lib.rs
      expect "$(tail -n +2 <<< "$lines" | grep -c "^$repo/$worktree/")" -eq 5
    }

    build first build
    own_paths first
    expect "$misses" -eq 7

    # Made after the server started, and its paths are its own. `plain`,
    # `included` and `versioned` are hits. So are `expanded` and `generated`, but
    # they hold a path of `first`, and compile again.
    worktree second
    build second build
    own_paths second
    expect "$hits" -eq 5
    build first check
    worktree third
    build third check
    expect "$hits" -eq 5
    own_paths second

    # A clone elsewhere shares nothing, as its paths are no sibling's.
    git clone --quiet "$repo/.bare" "$TMPDIR/elsewhere/clone" --branch trunk
    (repo=$TMPDIR/elsewhere; build clone build; own_paths clone; expect "$hits" -eq 0)

    # Its own crates come from the cache once it has compiled them.
    rm -r "$repo/second/target"
    build second build
    own_paths second
    expect "$misses" -eq 0

    # `main` compiles incrementally, and caches what it compiles at a commit.
    echo 'pub fn committed() {}' >> "$repo/first/plain/src/lib.rs"
    commit "$repo/first"
    worktree main
    build main build
    own_paths main
    expect -d "$repo/main/target/debug/incremental"
    expect -n "$(ls "$repo/main/target/debug/incremental")"
    worktree fourth
    build fourth build -p plain
    expect "$hits" -eq 1
    expect "$misses" -eq 0
    build fourth build
    own_paths fourth
    expect -z "$(ls "$repo/fourth/target/debug/incremental")"

    # An edit in `main` skips the cache.
    echo 'pub fn edited() {}' >> "$repo/main/plain/src/lib.rs"
    build main build
    own_paths main
    expect "$hits" -eq 0
    expect "$misses" -eq 0

    # Elsewhere incremental is a choice, and the compiler's errors get through.
    (export CARGO_INCREMENTAL=1; build fourth build)
    expect -n "$(ls "$repo/fourth/target/debug/incremental")"
    echo 'pub fn broken() -> u32 { "" }' >> "$repo/second/plain/src/lib.rs"
    if (build second check) 2> broken.log; then exit 1; fi
    grep -q 'mismatched types' broken.log

    # Not a compile, so sccache sees it as is.
    sccache --version | grep -q '^sccache '
  ''
