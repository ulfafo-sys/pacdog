# fish completion for pacdog

# The words before the cursor, plus the one being typed if it's a group of flags like -Sy.
function __pacdog_words
    commandline -opc
    set -l current (commandline -ct)
    string match -qr '^-[A-Za-z]+$' -- $current; and echo -- $current
end

# The operation letter: S, R, Q, D, U or B. Fails if none is given yet.
function __pacdog_op
    set -l found (__pacdog_words | string match -r '^-[a-z]*[SRQDUB][A-Za-z]*$' | string match -r '[SRQDUB]')
    and echo $found[1]
end

# __pacdog_may_use OP: no other operation is given. OP itself has to stay valid once typed, or
# fish won't add more letters to it.
function __pacdog_may_use
    set -l op (__pacdog_op)
    or return 0
    test $op = $argv[1]
end

# __pacdog_is OP: the operation is OP.
function __pacdog_is
    test "$(__pacdog_op)" = $argv[1]
end

# __pacdog_has LETTERS: one of these flags has been given.
function __pacdog_has
    __pacdog_words | string match -qr -- "^-[A-Za-z]*[$argv[1]]"
end

# The word being typed isn't an option, so a target fits there.
function __pacdog_at_target
    not string match -q -- '-*' (commandline -ct)
end

# The value given to a global option, as --name VALUE or --name=VALUE.
function __pacdog_value
    set -l words (commandline -opc)
    set -l value
    for i in (seq (count $words))
        if test "$words[$i]" = --$argv[1]
            set value $words[(math $i + 1)]
        else if set -l match (string match -r -- "^--$argv[1]=(.*)" $words[$i])
            set value $match[2]
        end
    end
    test -n "$value"; or return 1
    string replace -r '^~' -- $HOME $value
end

function __pacdog_root
    set -l root (__pacdog_value root)
    or set root /
    string trim -r -c / -- $root
end

# Where the recipes are: --repo, then repo.dir in the config, then the synced copy.
function __pacdog_repo
    __pacdog_value repo; and return
    set -l root (__pacdog_root)
    set -l config (__pacdog_value config)
    or set config $root/etc/pacdog.toml
    if test -r "$config"
        set -l dir (awk '/^[ \t]*\[/ { repo = /^[ \t]*\[repo\]/ }
            repo && /^[ \t]*dir[ \t]*=/ { split($0, q, /["\047]/); print q[2]; exit }' $config)
        if test -n "$dir"
            echo $dir
            return
        end
    end
    echo $root/var/lib/pacdog/repos/main
end

# Prints "name<TAB>summary" for each TOML file, named after its directory.
function __pacdog_describe
    test (count $argv) -gt 0; or return
    awk 'function flush() { if (name != "") print name "\t" summary }
        FNR == 1 { flush(); n = split(FILENAME, p, "/"); name = p[n - 1]; summary = ""; top = 1 }
        /^\[/ { top = 0 }
        top && /^summary[ \t]*=/ {
            summary = $0
            sub(/^summary[ \t]*=[ \t]*["\047]/, "", summary)
            sub(/["\047][ \t]*$/, "", summary)
        }
        END { flush() }' $argv 2>/dev/null
end

function __pacdog_installed
    set -l files (__pacdog_root)/var/lib/pacdog/local/*/meta.toml
    __pacdog_describe $files
end

function __pacdog_recipes
    set -l files (__pacdog_repo)/*/pkg.toml
    __pacdog_describe $files
end

complete -c pacdog -f

# Operations
complete -c pacdog -n '__pacdog_may_use S' -s S -d 'Build and install from recipes'
complete -c pacdog -n '__pacdog_may_use R' -s R -d 'Remove packages'
complete -c pacdog -n '__pacdog_may_use Q' -s Q -d 'Query installed packages'
complete -c pacdog -n '__pacdog_may_use D' -s D -d 'Change why packages are installed'
complete -c pacdog -n '__pacdog_may_use U' -s U -d 'Install package files'
complete -c pacdog -n '__pacdog_may_use B' -s B -d 'Build without installing'

# -S
complete -c pacdog -n '__pacdog_is S' -s y -d 'Refresh the recipe repo'
complete -c pacdog -n '__pacdog_is S' -s u -d 'Upgrade everything'
complete -c pacdog -n '__pacdog_is S' -s w -d 'Fetch sources only'
complete -c pacdog -n '__pacdog_is S' -s i -d 'Show a recipe'
complete -c pacdog -n '__pacdog_is S' -s s -d 'Search recipes (regex)'
complete -c pacdog -n '__pacdog_is S' -s c -d 'Clean the package cache'
complete -c pacdog -n '__pacdog_is S' -s f -d 'Build even if cached'

# -R
complete -c pacdog -n '__pacdog_is R' -s s -d 'Also remove unneeded dependencies'
complete -c pacdog -n '__pacdog_is R' -s c -d 'Also remove packages that depend on it'
complete -c pacdog -n '__pacdog_is R' -s n -d "Don't keep .pacsave files"

# -Q
complete -c pacdog -n '__pacdog_is Q' -s s -d 'Search installed packages (regex)'
complete -c pacdog -n '__pacdog_is Q' -s i -d 'Show package info'
complete -c pacdog -n '__pacdog_is Q' -s l -d 'List files'
complete -c pacdog -n '__pacdog_is Q' -s o -d 'Which package owns a file'
complete -c pacdog -n '__pacdog_is Q' -s k -d 'Check files'
complete -c pacdog -n '__pacdog_is Q' -s p -d 'Read a package file'
complete -c pacdog -n '__pacdog_is Q' -s e -d 'Explicitly installed'
complete -c pacdog -n '__pacdog_is Q' -s d -d 'Installed as dependencies'
complete -c pacdog -n '__pacdog_is Q' -s t -d 'Not needed by anything'
complete -c pacdog -n '__pacdog_is Q' -s m -d 'No recipe'

# -B
complete -c pacdog -n '__pacdog_is B' -s f -d 'Build even if cached'
complete -c pacdog -n '__pacdog_is B' -s l -d 'Only check recipes for mistakes'

# Long options of some operations
complete -c pacdog -n '__pacdog_is S; or __pacdog_is U' -l needed -d "Skip what's up to date"
complete -c pacdog -n '__pacdog_is S; or __pacdog_is U; or __pacdog_is D' -l asdeps -d 'Mark as a dependency'
complete -c pacdog -n '__pacdog_is D' -l asexplicit -d 'Keep until removed by name'
complete -c pacdog -n '__pacdog_is S; or __pacdog_is U' -l overwrite -x -d 'Replace unowned files matching GLOB'

# Global options
complete -c pacdog -l root -x -a '(__fish_complete_directories)' -d 'Manage the system in DIR'
complete -c pacdog -l buildroot -x -a '(__fish_complete_directories)' -d 'System that builds see as /'
complete -c pacdog -l repo -x -a '(__fish_complete_directories)' -d 'Use the recipes in DIR'
complete -c pacdog -l config -r -F -d 'Config file'
complete -c pacdog -l noconfirm -d "Don't ask"
complete -c pacdog -l print -d 'Show the plan and stop'
complete -c pacdog -s q -d 'Print names only'
complete -c pacdog -s v -d 'More detail'
complete -c pacdog -s h -l help -d 'Show help'
complete -c pacdog -s V -l version -d 'Show the version, and a dog'

# Targets
complete -c pacdog -n '__pacdog_at_target; and begin; __pacdog_is S; and not __pacdog_has sc; end' -a '(__pacdog_recipes)'
complete -c pacdog -n '__pacdog_at_target; and begin; __pacdog_is B; end' -a '(__pacdog_recipes)'
complete -c pacdog -n '__pacdog_at_target; and begin; __pacdog_is B; end' -a '(__fish_complete_directories)'
complete -c pacdog -n '__pacdog_at_target; and begin; __pacdog_is R; or __pacdog_is D; end' -a '(__pacdog_installed)'
complete -c pacdog -n '__pacdog_at_target; and begin; __pacdog_is Q; and not __pacdog_has sop; end' -a '(__pacdog_installed)'
complete -c pacdog -n '__pacdog_at_target; and begin; __pacdog_is Q; and __pacdog_has o; end' -F
complete -c pacdog -n '__pacdog_at_target; and begin; __pacdog_is Q; and __pacdog_has o; end' -a '(__fish_complete_command)'
complete -c pacdog -n '__pacdog_at_target; and begin; __pacdog_is Q; and __pacdog_has p; end' -k -a '(__fish_complete_suffix .pkg.tar.zst)'
complete -c pacdog -n '__pacdog_at_target; and begin; __pacdog_is U; end' -k -a '(__fish_complete_suffix .pkg.tar.zst)'
