function skills --description 'npx skills, showing dotfiles changes for manual handling'
    env -u XDG_STATE_HOME npx skills $argv
    set -l rc $status
    if contains -- "$argv[1]" add remove update
        set -l changes (git -C ~/.config/nixos/main status --short home/.agents)
        if test -n "$changes"
            echo "skills: changes in ~/.config/nixos/main (stage & commit yourself):"
            printf '%s\n' $changes
        end
    end
    return $rc
end
