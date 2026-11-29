# What ./home.nix links into $HOME, as paths relative to both $HOME and the
# repository's home/, with no leading or trailing "/" and no "." or "..". A
# directory is linked whole, so whatever a tool writes into it lands in the
# checkout.
#
# Unlike Stow, nothing under home/ is linked unless it is listed here. The
# `home-links` check in checks.nix fails when a file under home/ is not covered
# by an entry, or an entry is malformed, repeated, inside another, or names a
# path that does not exist.
{
  common = [
    # The skills CLI writes the lock file and the installed skills here.
    ".agents"
    ".claude/commands"
    # Claude Code rewrites this file, which is why every link is live.
    ".claude/settings.json"
    ".claude/skills"
    ".claude/statusline.sh"
    ".claude/themes/gruvbox.json"
    ".codex/config.toml"
    ".config/atuin/config.toml"
    ".config/fish/aliases"
    ".config/fish/config.fish"
    ".config/fish/functions/cashu.fish"
    ".config/fish/functions/claude.fish"
    ".config/fish/functions/pi.fish"
    ".config/fish/functions/skills.fish"
    ".config/ghostty/config"
    # lazy.nvim rewrites lazy-lock.json.
    ".config/nvim"
    ".config/starship.toml"
    # wt rewrites config.toml.
    ".config/wt"
    ".config/zellij/config.kdl"
    ".gemini/config/config.json"
    ".local/bin/cargo-notify"
    ".local/share/icons/notifications"
    ".pi/agent/settings.json"
    "wallpapers"
  ];

  linux = [
    ".config/autostart/ibus-daemon.desktop"
    ".config/hypr/.luarc.json"
    ".config/hypr/hyprland.lua"
    ".config/pulse/client.conf"
    ".config/waybar"
  ];

  darwin = [
    ".aerospace.toml"
  ];
}
