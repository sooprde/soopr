# Session-local defaults. Leave user themes, universal variables and prompts alone.
status is-interactive; or return
set -g fish_greeting
set -q fish_autosuggestion_enabled; or set -g fish_autosuggestion_enabled 1

function __soopr_default_color --argument-names key color
    set -qU $key; and return
    if not set -q $key; or contains -- --theme=default $$key
        set -g $key $color
    end
end
__soopr_default_color fish_color_autosuggestion 788399
__soopr_default_color fish_color_command 81b6e6
__soopr_default_color fish_color_quote 98bf9b
__soopr_default_color fish_color_comment 838ca1
functions -e __soopr_default_color

if string match -qr '^(embedded:|/usr/share/fish/)' -- (functions --details fish_prompt)
    function fish_prompt
        set -l last_status $status
        set_color brblue
        printf '%s ' (prompt_pwd)
        if test $last_status -eq 0
            set_color brcyan
        else
            set_color brred
        end
        printf '❯ '
        set_color normal
    end
end
