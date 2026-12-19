source ~/.config/fish/aliases

if status is-interactive
    # Warn when the running NixOS/nix-darwin generation lags behind ~/.config/nixos/main.
    function __nixos_check_rebuild_drift
        set -l repo ~/.config/nixos/main
        test -d "$repo"; or return

        set -l head_rev (git --no-optional-locks -C "$repo" rev-parse --verify --quiet HEAD 2>/dev/null)
        string match -qr '^[0-9a-f]{40}$' -- "$head_rev"; or return

        set -l running_rev ""
        if test -r /etc/nixos-revision
            set running_rev (string replace -r -- '-dirty$' '' (string trim (cat /etc/nixos-revision 2>/dev/null)))
        end

        if string match -qr '^[0-9a-f]{40}$' -- "$running_rev"
            if test "$running_rev" = "$head_rev"
                return
            end
            set -l short_run (string sub -l 7 -- "$running_rev")
            set -l short_head (string sub -l 7 -- "$head_rev")
            set -l subject (git --no-optional-locks -C "$repo" log -1 --format=%s "$head_rev" 2>/dev/null)
            if git --no-optional-locks -C "$repo" merge-base --is-ancestor "$running_rev" "$head_rev" 2>/dev/null
                set -l behind (git --no-optional-locks -C "$repo" rev-list --count "$running_rev..$head_rev" 2>/dev/null)
                set_color yellow
                echo "warning: running generation ($short_run) is $behind commit(s) behind main ($short_head: $subject) — run `rebuild`"
                set_color normal
            else
                set_color yellow
                echo "warning: running generation ($short_run) differs from main ($short_head: $subject) — run `rebuild`"
                set_color normal
            end
        else if test -L /run/current-system
            # Fallback for generations built before /etc/nixos-revision existed.
            set -l sys_mtime (stat -c %Y /run/current-system 2>/dev/null; or stat -f %m /run/current-system 2>/dev/null)
            set -l head_time (git --no-optional-locks -C "$repo" log -1 --format=%ct "$head_rev" 2>/dev/null)
            if string match -qr '^[0-9]+$' -- "$sys_mtime"
                and string match -qr '^[0-9]+$' -- "$head_time"
                and test "$sys_mtime" -gt 0 -a "$head_time" -gt "$sys_mtime"
                set -l short_head (string sub -l 7 -- "$head_rev")
                set -l subject (git --no-optional-locks -C "$repo" log -1 --format=%s "$head_rev" 2>/dev/null)
                set_color yellow
                echo "warning: running generation predates main ($short_head: $subject) — run `rebuild`"
                set_color normal
            end
        end
    end
    __nixos_check_rebuild_drift
end

set -g fish_greeting

fish_vi_key_bindings

direnv hook fish | source

atuin init fish | source
starship init fish | source
zoxide init fish | source

# Guarded, unlike the lines above: wt is installed by the NixOS config, so it
# is absent until the next `nixos-rebuild switch` and on any host that does
# not install it.
if command -q wt
    wt shell-init fish | source
end

# Bind kubectl to a cluster based on directory, so the wrong cluster can't be
# inherited between terminals. Unknown dirs unset KUBECONFIG → no silent default.
function __kube_autoselect --on-variable PWD
    switch $PWD
        case /home/lorenzo/Projects/misc/homelab '/home/lorenzo/Projects/misc/homelab/*'
            set -gx KUBECONFIG ~/.kube/homelab.yaml
        case /home/lorenzo/Projects/Work '/home/lorenzo/Projects/Work/*'
            set -gx KUBECONFIG ~/.kube/work.yaml
        case '*'
            set -e KUBECONFIG
    end
end
__kube_autoselect

# Codex's garimpo MCP token (write scope, minted per machine). Absent on a host
# that has none. Read once per shell, so a replaced token needs a new shell.
if test -r ~/.config/garimpo-mcp/codex.token
    set -gx GARIMPO_MCP_TOKEN (cat ~/.config/garimpo-mcp/codex.token)
end

function y
    set tmp (mktemp -t "yazi-cwd.XXXXXX")
    yazi $argv --cwd-file="$tmp"
    if read -z cwd <"$tmp"; and [ -n "$cwd" ]; and [ "$cwd" != "$PWD" ]
        builtin cd -- "$cwd"
    end
    rm -f -- "$tmp"
end
