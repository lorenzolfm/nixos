function skills --description 'npx skills, showing dotfiles changes for manual handling'
    env -u XDG_STATE_HOME npx skills $argv
    set -l rc $status
    if contains -- "$argv[1]" add remove update
        # ~/.agents is Home Manager's link into the checkout's home/ (hosts/common/home.nix),
        # so the checkout is read from it rather than named twice.
        set -l home (path dirname (path resolve ~/.agents))
        set -l changes (git -C $home status --short .agents)
        if test -n "$changes"
            echo "skills: changes in $home (stage & commit yourself):"
            printf '%s\n' $changes
        end
    end
    return $rc
end
