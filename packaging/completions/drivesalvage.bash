# SPDX-License-Identifier: GPL-3.0-or-later
# bash completion for drivesalvage: commands and subcommands; files and devices
# otherwise. Installed to /usr/share/bash-completion/completions/drivesalvage.

_drivesalvage() {
    local cur prev words cword
    _init_completion 2>/dev/null || {
        cur=${COMP_WORDS[COMP_CWORD]}
        prev=${COMP_WORDS[COMP_CWORD-1]}
        words=("${COMP_WORDS[@]}")
        cword=$COMP_CWORD
    }
    local cmds="identify logs map image nand cd disc disk inspect hash verify redumper convert master optical quality audio dsr ecc vdrive diagnose firmware db burn write-image dv"
    cmds="$cmds archive"
    cmds="$cmds alert loader service"
    local common="--json --help --force --progress"

    if (( cword == 1 )); then
        COMPREPLY=($(compgen -W "$cmds --help --version" -- "$cur"))
        return
    fi
    case "$prev" in
        --progress) COMPREPLY=($(compgen -W "text jsonl none" -- "$cur")); return ;;
        --type) COMPREPLY=($(compgen -W "ata nvme optical" -- "$cur")); return ;;
        --engine) COMPREPLY=($(compgen -W "native ddrescue" -- "$cur")); return ;;
        --view) COMPREPLY=($(compgen -W "auto udf iso hfs" -- "$cur")); return ;;
        --scan) COMPREPLY=($(compgen -W "auto always never" -- "$cur")); return ;;
        --mode) COMPREPLY=($(compgen -W "raw cooked auto burst test-copy paranoid tao sao" -- "$cur")); return ;;
        --to) COMPREPLY=($(compgen -W "cue iso ccd raw chd chd-cd chd-dvd mds nrg" -- "$cur")); return ;;
        --format) COMPREPLY=($(compgen -W "image user-data cue ccd wav flac" -- "$cur")); return ;;
        --redundancy) COMPREPLY=($(compgen -W "low normal high" -- "$cur")); return ;;
        --medium) COMPREPLY=($(compgen -W "cd74 cd dvd dvd-dl bd bd-dl unknown" -- "$cur")); return ;;
        --sink) COMPREPLY=($(compgen -W "desktop ntfy webhook email" -- "$cur")); return ;;
        --loader) COMPREPLY=($(compgen -W "sim program:" -- "$cur")); return ;;
    esac
    local sub=""
    if (( cword == 2 )); then
        case "${words[1]}" in
            map) sub="stats check" ;;
            nand) sub="reconstruct synth" ;;
            cd) sub="check" ;;
            disc) sub="files extract sessions salvage" ;;
            disk) sub="parts files extract info" ;;
            redumper) sub="import" ;;
            optical) sub="identify read recover merge" ;;
            audio) sub="info rip verify names compare" ;;
            dv) sub="list status control capture recover convert info avi" ;;
            archive) sub="run retry list show search duplicates rebuild export note check batches batch preset" ;;
            alert) sub="test send storage events config" ;;
            loader) sub="list info status load unload reject home pause resume recover abort test" ;;
            service) sub="enable disable status config call watch run library-check" ;;
            dsr) sub="init info import merge export verify repair" ;;
            ecc) sub="create augment verify repair info" ;;
            vdrive) sub="probe mount unmount list eject load daemon data-mount data-unmount" ;;
            firmware) sub="identify hash-package match" ;;
            db) sub="list show validate" ;;
        esac
    fi
    if [[ -n $sub ]]; then
        COMPREPLY=($(compgen -W "$sub" -- "$cur"))
    elif [[ $cur == -* ]]; then
        COMPREPLY=($(compgen -W "$common" -- "$cur"))
    else
        COMPREPLY=($(compgen -f -- "$cur"))
        compopt -o filenames 2>/dev/null
    fi
}
complete -F _drivesalvage drivesalvage
