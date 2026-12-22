# SPDX-License-Identifier: GPL-3.0-or-later
# fish completion for drivesalvage: commands and subcommands; files otherwise.
# Installed to /usr/share/fish/vendor_completions.d/drivesalvage.fish.

set -l cmds identify logs map image nand cd disc disk inspect hash verify redumper convert master optical quality audio dsr ecc vdrive diagnose firmware db burn write-image dv
set -a cmds archive
set -a cmds alert loader service

complete -c drivesalvage -n "not __fish_seen_subcommand_from $cmds" -a "$cmds"
complete -c drivesalvage -n "not __fish_seen_subcommand_from $cmds" -l version -d 'Show the version'
complete -c drivesalvage -l help -s h -d 'Show help'
complete -c drivesalvage -l json -d 'Machine-readable output'
complete -c drivesalvage -l force -d 'Replace an existing output'
complete -c drivesalvage -l progress -x -a 'text jsonl none' -d 'Progress output'

complete -c drivesalvage -n '__fish_seen_subcommand_from map' -a 'stats check'
complete -c drivesalvage -n '__fish_seen_subcommand_from nand' -a 'reconstruct synth'
complete -c drivesalvage -n '__fish_seen_subcommand_from cd' -a 'check'
complete -c drivesalvage -n '__fish_seen_subcommand_from disc' -a 'files extract sessions salvage'
complete -c drivesalvage -n '__fish_seen_subcommand_from disk' -a 'parts files extract info'
complete -c drivesalvage -n '__fish_seen_subcommand_from redumper' -a 'import'
complete -c drivesalvage -n '__fish_seen_subcommand_from optical' -a 'identify read recover merge'
complete -c drivesalvage -n '__fish_seen_subcommand_from audio' -a 'info rip verify names compare'
complete -c drivesalvage -n '__fish_seen_subcommand_from dv' -a 'list status control capture recover convert info avi'
complete -c drivesalvage -n '__fish_seen_subcommand_from archive' -a 'run retry list show search duplicates rebuild export note check batches batch preset'
complete -c drivesalvage -n '__fish_seen_subcommand_from alert' -a 'test send storage events config'
complete -c drivesalvage -n '__fish_seen_subcommand_from loader' -a 'list info status load unload reject home pause resume recover abort test'
complete -c drivesalvage -n '__fish_seen_subcommand_from service' -a 'enable disable status config call watch run library-check'
complete -c drivesalvage -n '__fish_seen_subcommand_from dsr' -a 'init info import merge export verify repair'
complete -c drivesalvage -n '__fish_seen_subcommand_from ecc' -a 'create augment verify repair info'
complete -c drivesalvage -n '__fish_seen_subcommand_from vdrive' -a 'probe mount unmount list eject load daemon data-mount data-unmount'
complete -c drivesalvage -n '__fish_seen_subcommand_from firmware' -a 'identify hash-package match'
complete -c drivesalvage -n '__fish_seen_subcommand_from db' -a 'list show validate'
