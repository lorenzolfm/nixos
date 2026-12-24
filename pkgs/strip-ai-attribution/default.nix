# A git hook that removes what AI tools add to a commit message to credit
# themselves, whichever tool wrote it and whatever its own settings say.
#
# Each host's system git config runs it as a `hook.<name>.command`, not through
# core.hooksPath: git runs those besides a repo's own hooks, and a repo that
# sets its own hooksPath cannot turn them off. It runs on commit-msg, after the
# editor, and on prepare-commit-msg, which --no-verify does not skip.
#
# Co-authors match by address, never by name, so a person called Claude stays.
{
  lib,
  gnused,
  writeShellApplication,
}: let
  addresses = lib.concatStringsSep "|" [
    "[^<>]*@([a-z0-9-]+\\.)*(anthropic|openai|cursor)\\.com"
    # GitHub's bot accounts, with or without the numeric ID in front.
    "([0-9]+\\+)?(copilot|(claude|chatgpt|codex|copilot|cursor|devin|gemini|google-labs)[a-z0-9-]*\\[bot\\])@users\\.noreply\\.github\\.com"
    "copilot@github\\.com"
  ];
in
  writeShellApplication {
    name = "strip-ai-attribution";
    text = ''
      ${lib.getExe gnused} -E -i \
        -e '/^[[:space:]]*Co-authored-by:.*<(${addresses})>[[:space:]]*$/Id' \
        -e '/^[[:space:]]*Claude-Session:/Id' \
        -e '/^[^[:alnum:]]*Generated with \[?(Claude Code|Codex)\>/Id' \
        "$1"
    '';
  }
