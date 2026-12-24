# Commits through a real git that runs the hook the way the hosts configure it.
{
  pkgs,
  gate,
}: let
  hook = pkgs.lib.getExe (pkgs.callPackage ./. {});
in
  gate "strip-ai-attribution" [pkgs.git] ''
    export GIT_CONFIG_SYSTEM=$TMPDIR/gitconfig
    cat > "$GIT_CONFIG_SYSTEM" <<'EOF'
    [user]
    name = Lorenzo
    email = lorenzo@example.com
    [hook "strip-ai-attribution"]
    event = prepare-commit-msg
    event = commit-msg
    command = ${hook}
    EOF

    git init --quiet repo
    cd repo

    expect() {
      if [ "$(git log -1 --format=%B)" != "$1" ]; then
        echo "strip-ai-attribution: $2: got this message:" >&2
        git log -1 --format=%B >&2
        exit 1
      fi
    }
    commit() { git commit --quiet --allow-empty "$@"; }

    credited='Subject

    Body that mentions Claude and Codex.

    🤖 Generated with [Claude Code](https://claude.com/claude-code)

    Co-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>
    Co-authored-by: Codex <noreply@openai.com>
    Co-authored-by: Cursor <cursoragent@cursor.com>
    Co-authored-by: Copilot <175728472+Copilot@users.noreply.github.com>
    Co-authored-by: google-labs-stitch[bot] <315546542+google-labs-stitch[bot]@users.noreply.github.com>
    Claude-Session: https://claude.ai/code/session_1'
    clean='Subject

    Body that mentions Claude and Codex.'

    commit -m "$credited"
    expect "$clean" "commit -m"

    commit --no-verify -m "$credited"
    expect "$clean" "commit --no-verify"

    printf '%s\n' "$credited" > ../message
    GIT_EDITOR='cp ../message' commit
    expect "$clean" "a message written in the editor"

    # A repo's own hooksPath neither turns the hook off nor is turned off by it.
    mkdir ../hooks
    printf '#!%s\ntouch ../ran\n' "$SHELL" > ../hooks/commit-msg
    chmod +x ../hooks/commit-msg
    git -c core.hooksPath=../hooks commit --quiet --allow-empty -m "$credited"
    expect "$clean" "a repo with its own hooksPath"
    [ -e ../ran ] || { echo "strip-ai-attribution: the repo's own hook did not run" >&2; exit 1; }

    people='Subject

    Co-authored-by: Claude Martin <claude.martin@example.com>
    Co-authored-by: Ana <1+ana@users.noreply.github.com>
    Signed-off-by: Lorenzo <lorenzo@example.com>'
    commit -m "$people"
    expect "$people" "people's trailers"
  ''
