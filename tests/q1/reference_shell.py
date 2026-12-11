"""Carry Bash variables, options, functions and cwd between registered tool calls."""
import hashlib
import re
import shlex


# Both tools start a fresh shell on each invocation. Save only changes to the
# inherited variables. PIDs, Bash's internal arrays and clocks stay local.
SNAPSHOT = r'''
__tb_lines() {
    # Split the captured builtin output in memory. Its declaration text can
    # contain glob characters. local - restores the caller's shell options.
    if ! local IFS=$'\n' 2>/dev/null; then
        # A user may have made IFS readonly during the command we are saving.
        builtin mapfile -t __tb_lines_out <<< "$1"
        return
    fi
    local -
    set -f
    __tb_lines_out=($1)
}
__tb_snapshot() {
    local __tb_key __tb_index __tb_value
    local -a __tb_lines_out __tb_keys=()
    local -A __tb_present=()
    __tb_lines "$(compgen -v)"
    for __tb_key in "${__tb_lines_out[@]}"; do
        case "$__tb_key" in
            __tb_*|BASH*|EUID|UID|PPID|SHELLOPTS|DIRSTACK|GROUPS|FUNCNAME|LINENO|PIPESTATUS|RANDOM|SRANDOM|SECONDS|EPOCH*|PWD|OLDPWD|_) continue ;;
        esac
        __tb_keys+=("$__tb_key")
    done
    # Bash prints declarations in argument order and quotes embedded newlines.
    # Keep the full declaration for shells that print a value on several lines.
    if (( ${#__tb_keys[@]} )); then
        __tb_lines "$(builtin declare -p -- "${__tb_keys[@]}")"
        if (( ${#__tb_lines_out[@]} != ${#__tb_keys[@]} )); then
            __tb_lines_out=()
            for __tb_key in "${__tb_keys[@]}"; do
                __tb_lines_out+=("$(builtin declare -p -- "$__tb_key")")
            done
        fi
    fi
    for __tb_index in "${!__tb_keys[@]}"; do
        __tb_key=${__tb_keys[$__tb_index]}
        __tb_value=${__tb_lines_out[$__tb_index]}
        if [[ $1 == initial ]]; then
            __tb_initial[$__tb_key]=$__tb_value
        else
            __tb_present[$__tb_key]=1
            if [[ "$__tb_value" != "${__tb_initial[$__tb_key]-}" ]]; then
                printf '%s\n' "$__tb_value"
            fi
        fi
    done
    if [[ $1 == changes ]]; then
        for __tb_key in "${!__tb_initial[@]}"; do
            if [[ -z ${__tb_present[$__tb_key]+declared} ]]; then printf 'unset %s\n' "$__tb_key"; fi
        done
    fi
}
__tb_initial_set=$SHELLOPTS
__tb_initial_shopt=$BASHOPTS
__tb_options() {
    local __tb_before=$1 __tb_after=$2 __tb_on=$3 __tb_off=$4 __tb_opt
    for __tb_opt in ${__tb_after//:/ }; do
        [[ :$__tb_before: == *":$__tb_opt:"* ]] || printf '%s %s\n' "$__tb_on" "$__tb_opt"
    done
    for __tb_opt in ${__tb_before//:/ }; do
        [[ :$__tb_after: == *":$__tb_opt:"* ]] || printf '%s %s\n' "$__tb_off" "$__tb_opt"
    done
}
declare -A __tb_initial=()
__tb_snapshot initial
'''
SAVE = r'''
{
    printf 'cd -- %q\n' "$PWD"
    __tb_snapshot changes
    for __tb_fn in $(compgen -A function); do
        if [[ "$__tb_fn" != __tb_* ]]; then declare -f "$__tb_fn"; fi
    done
    alias -p
    printf 'umask %s\n' "$(umask)"
    __tb_options "$__tb_initial_shopt" "$BASHOPTS" "shopt -s" "shopt -u"
    __tb_options "$__tb_initial_set" "$SHELLOPTS" "set -o" "set +o"
} > "$__tb_state"
'''


def variable_file(sha, name):
    if not re.fullmatch(r"[0-9a-f]{64}", sha) or not isinstance(name, str) or not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name):
        raise ValueError("invalid shell result binding")
    return "/tmp/.terminal-bench-value-" + sha + "-" + name


def import_variables(sha, names, command):
    lines = []
    for name in names:
        path = shlex.quote(variable_file(sha, name))
        # Match Bash command substitution, including removal of trailing newlines.
        lines.extend([f"test -f {path} || exit 1", f"{name}=$(< {path})", f"rm -- {path} || exit 1"])
    return "\n".join([*lines, command])


def shell_turn(command, sha, *, first, last, directory="/app", state_directory="/tmp"):
    """Run each upstream command once, retaining the state used by the reference scripts."""
    if first and last:
        return command
    path = shlex.quote(state_directory + "/.terminal-bench-shell-" + sha)
    prefix = "cd -- " + shlex.quote(directory) + " || exit 1\n__tb_state=" + path + "\n"
    restore = ('test ! -e "$__tb_state" || exit 1\n' if first else
               'test -f "$__tb_state" || exit 1\nsource "$__tb_state" || exit 1\n')
    if last:
        return prefix + restore + 'rm -- "$__tb_state" || exit 1\n' + command
    return prefix + SNAPSHOT + restore + command + '\n__tb_rc=$?\n' + SAVE.rstrip() + ' || exit 1\nexit "$__tb_rc"\n'


def bash_stdin(command):
    # Parse the complete block before any of its commands can read stdin.
    return "{\n" + command + "\n}\n"


def bash_heredoc(command):
    text = bash_stdin(command)
    delimiter = "TB_" + hashlib.sha256(text.encode()).hexdigest()
    while delimiter in text.splitlines():
        delimiter += "_"
    return f"exec /bin/bash -s <<'{delimiter}'\n{text}{delimiter}\n"
