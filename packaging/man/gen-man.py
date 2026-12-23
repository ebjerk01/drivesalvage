#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Generate the drivesalvage(1) and drivesalvage-gui(1) man pages.

drivesalvage(1) is built from the CLI's own help text (`drivesalvage --help`,
`drivesalvage audio --help`), so the man page always matches the binary it
ships with. drivesalvage-gui(1) is the short text below.

usage: gen-man.py <drivesalvage binary> <out dir> [--date YYYY-MM-DD]
Writes <out dir>/drivesalvage.1.gz and drivesalvage-gui.1.gz (gzip -n, so the
output depends only on the inputs) and the uncompressed .1 files.
"""

import argparse
import datetime
import gzip
import os
import re
import subprocess
import sys


def esc(text: str) -> str:
    """Escape for roff: backslashes, and minus signs that start an option."""
    text = text.replace("\\", "\\e")
    # A hyphen at the start of a word (an option, a negative number) is a
    # minus sign; hyphens inside words stay hyphens.
    text = re.sub(r"(?<![\w\-])-", r"\\-", text)
    text = re.sub(r"(?<=\\-)-", r"\\-", text)
    return text


def line(text: str) -> str:
    """One output text line; guard a leading control character."""
    text = esc(text)
    if text.startswith((".", "'")):
        text = "\\&" + text
    return text


def split_sections(help_text: str):
    """Split help text into (heading, [lines]) at lines like 'COMMANDS:'."""
    sections = []
    title = None
    cur = []
    head = re.compile(r"^([A-Z][A-Za-z ()]*[A-Za-z)])(?: \(.*\))?:\s*$|^([A-Z][A-Z ]+ \(.*\)):\s*$")
    for raw in help_text.splitlines():
        if raw.startswith("Policy:"):
            continue
        m = head.match(raw)
        if m and not raw.startswith(" "):
            sections.append((title, cur))
            title = raw.rstrip(":").strip()
            cur = []
        else:
            cur.append(raw.rstrip())
    sections.append((title, cur))
    return sections


def render_terms(lines):
    """Render an indented 'TERM   description' list as .TP entries, and
    unindented text as paragraphs."""
    out = []
    term_re = re.compile(r"^ {4}(\S.*?)(?: {2,}(\S.*))?$")
    para = []
    # The description column: where most continuation lines start. A term
    # that fills its column up to one space ("nand synth Write ...") is split
    # there.
    indents = {}
    for raw in lines:
        n = len(raw) - len(raw.lstrip(" "))
        if raw.strip() and n > 4:
            indents[n] = indents.get(n, 0) + 1
    cols = sorted(indents, key=lambda c: -indents[c])

    def flush_para():
        if para:
            out.append(".PP")
            out.extend(line(p) for p in para)
            para.clear()

    for raw in lines:
        if not raw.strip():
            flush_para()
            continue
        indent = len(raw) - len(raw.lstrip(" "))
        if indent == 0:
            para.append(raw.strip())
            continue
        flush_para()
        m = term_re.match(raw) if indent == 4 else None
        if m:
            term, desc = m.group(1).strip(), m.group(2)
            for col in cols if desc is None else []:
                if (
                    len(raw) > col
                    and raw[col - 1] == " "
                    and raw[col] != " "
                    and not raw[: col - 1].rstrip().endswith(",")
                ):
                    term, desc = raw[4:col].strip(), raw[col:]
                    break
            out.append(".TP")
            out.append("\\fB" + esc(term) + "\\fR")
            if desc:
                out.append(line(desc.strip()))
        else:
            out.append(line(raw.strip()))
    flush_para()
    return out


def render_pre(lines):
    out = [".nf"]
    for raw in lines:
        if raw.strip():
            out.append(line(raw))
        else:
            out.append("")
    out.append(".fi")
    return out


def th(name: str, version: str, date: str) -> str:
    return f'.TH {name} 1 "{date}" "drivesalvage {version}" "User Commands"'


def cli_page(binary: str, date: str) -> str:
    def run(*args):
        return subprocess.run(
            [binary, *args], check=True, capture_output=True, text=True
        ).stdout

    version_out = run("--version").strip()
    version = version_out.split()[1] if len(version_out.split()) > 1 else ""
    main_help = run("--help")
    audio_help = run("audio", "--help")

    sections = split_sections(main_help)
    preamble = sections[0][1]
    summary = "open-source disc and drive recovery toolkit"
    for p in preamble:
        if " - " in p:
            summary = p.split(" - ", 1)[1].strip()
            break

    out = [
        th("DRIVESALVAGE", version, date),
        ".SH NAME",
        "drivesalvage \\- " + esc(summary),
    ]
    for title, body in sections[1:]:
        if title == "USAGE":
            out.append(".SH SYNOPSIS")
            out.extend(render_pre([b[4:] if b.startswith("    ") else b for b in body]))
            out.append(".SH DESCRIPTION")
            out.append(
                "drivesalvage backs up optical discs (CD, DVD, Blu-ray), rescues "
                "data from failing hard disks, SSDs and USB sticks, and works with "
                "disc images. It is read-only by default: commands that would "
                "change a medium or a device need explicit options and a "
                "confirmation. The desktop app is \\fBdrivesalvage\\-gui\\fR(1)."
            )
        else:
            out.append(f'.SH "{esc(title)}"')
            out.extend(render_terms(body))

    a_sections = split_sections(audio_help)
    out.append('.SH "AUDIO CD RIPPING"')
    out.append("Usage of \\fBdrivesalvage audio\\fR:")
    for title, body in a_sections:
        if title is None or title.lower() == "usage":
            usage = [b for b in body]
            while usage and not usage[0].strip():
                usage.pop(0)
            if usage:
                out.extend(render_pre([b[4:] if b.startswith("    ") else b for b in usage]))
        else:
            out.append(f'.SS "{esc(title)}"')
            out.extend(render_terms(body))

    out += [
        ".SH EXIT STATUS",
        "0 on success; 1 on a refusal, an error, or (for checking commands) "
        "when damage or a mismatch was found; 2 on a usage error; 128+N when a "
        "long operation was stopped by signal N. Each command's description "
        "above names its own rules.",
        ".SH FILES",
        ".TP",
        "\\fI$XDG_STATE_HOME/drivesalvage/\\fR",
        "Virtual drive state (\\fIvdrive\\-state.json\\fR), the vdrive daemon's "
        "log, and the desktop app's job index and work logs "
        "(\\fI$XDG_STATE_HOME\\fR defaults to \\fI~/.local/state\\fR).",
        ".TP",
        "\\fI/usr/lib/systemd/user/drivesalvage\\-vdrive.service\\fR",
        "Optional user unit that restores virtual drives at login; enable it "
        "with \\fBsystemctl \\-\\-user enable \\-\\-now drivesalvage\\-vdrive.service\\fR.",
        ".TP",
        "\\fI/usr/lib/systemd/user/drivesalvage\\-library\\-check@.timer\\fR",
        "Optional weekly \\fBarchive check\\fR of a library, not enabled; enable it with "
        "\\fBsystemctl \\-\\-user enable \\-\\-now "
        "drivesalvage\\-library\\-check@$(systemd\\-escape \\-\\-path LIB).timer\\fR.",
        ".TP",
        "\\fI/usr/lib/systemd/user/drivesalvage\\-service.service\\fR",
        "Optional background service (\\fBservice run\\fR), not enabled; turn it on in the "
        "app or with \\fBdrivesalvage service enable\\fR. Its control socket is "
        "\\fI$XDG_RUNTIME_DIR/drivesalvage/service.sock\\fR (owner only), its settings "
        "\\fI$XDG_CONFIG_HOME/drivesalvage/service.json\\fR, its queue "
        "\\fI$XDG_STATE_HOME/drivesalvage/service\\-state.json\\fR.",
        ".TP",
        "\\fI$XDG_CONFIG_HOME/drivesalvage/alerts.json\\fR, \\fIalerts\\-secrets.json\\fR",
        "Alert settings, and their passwords and tokens (readable only by the owner).",
        ".TP",
        "\\fI$XDG_CONFIG_HOME/drivesalvage/loaders/\\fR, \\fI/usr/lib/drivesalvage/loaders/\\fR",
        "Robot loader driver programs (\\fBloader list\\fR).",
        ".TP",
        "\\fI/usr/lib/udev/rules.d/70\\-drivesalvage.rules\\fR",
        "Access for the desktop user to optical drives, FireWire AV/C camcorders "
        "and the vhba control device. No access to other disks.",
        ".TP",
        "\\fI/usr/share/doc/drivesalvage/\\fR",
        "The handbook (\\fIHANDBOOK.md\\fR), the safety model (\\fISAFETY.md\\fR) "
        "and the guides for each feature.",
        ".SH SEE ALSO",
        "\\fBdrivesalvage\\-gui\\fR(1), \\fBddrescue\\fR(1), \\fBphotorec\\fR(8), "
        "\\fBudisksctl\\fR(1)",
    ]
    return "\n".join(out) + "\n", version


def gui_page(version: str, date: str) -> str:
    return "\n".join([
        th("DRIVESALVAGE-GUI", version, date),
        ".SH NAME",
        "drivesalvage\\-gui \\- desktop app for disc backups and drive rescue",
        ".SH SYNOPSIS",
        "\\fBdrivesalvage\\-gui\\fR [\\fB\\-\\-demo\\fR] [\\fB\\-\\-gallery\\fR]",
        ".br",
        "\\fBdrivesalvage\\-gui\\fR \\fB\\-\\-screenshot\\fR \\fIDIR\\fR "
        "[\\fB\\-\\-only\\fR \\fINAME\\fR]",
        ".br",
        "\\fBdrivesalvage\\-gui\\fR \\fB\\-\\-version\\fR | \\fB\\-\\-help\\fR",
        ".SH DESCRIPTION",
        "\\fBdrivesalvage\\-gui\\fR is the desktop app of drivesalvage, shown in "
        "the app grid as \\fBDrivesalvage\\fR. It backs up CDs, DVDs and Blu-ray "
        "discs into recovery projects that resume after an interruption, retries "
        "damaged areas, shows which files are intact or damaged and copies them "
        "out, rips audio CDs, archives shelves of discs into a library, rescues "
        "failing disks into an image with a GNU ddrescue map, reads files from "
        "disk images, ZFS pools and RAID sets, makes versioned file backups, "
        "creates, converts, verifies and burns images, and protects them with "
        "error-correction data. Every job keeps a work log.",
        ".PP",
        "The app is read-only by default: it never writes to the disc or disk it "
        "is saving. Burning a disc or writing a USB stick needs the Writing "
        "setting, the target's identity typed exactly and a confirmation. It "
        "runs every operation through the same allow-listed command layer as "
        "\\fBdrivesalvage\\fR(1).",
        ".PP",
        "The app uses the Wayland or X11 session it is started in; file and "
        "folder choosers go through the XDG desktop portal.",
        ".SH OPTIONS",
        ".TP",
        "\\fB\\-\\-demo\\fR",
        "Made-up drives and a made-up scratched disc; no device is opened and "
        "nothing is written. Shows the component gallery.",
        ".TP",
        "\\fB\\-\\-gallery\\fR",
        "Show the component gallery in the sidebar.",
        ".TP",
        "\\fB\\-\\-screenshot\\fR \\fIDIR\\fR",
        "Render the app's named states with demo data to PNG files in "
        "\\fIDIR\\fR with the software renderer (no window, no display), then exit.",
        ".TP",
        "\\fB\\-\\-only\\fR \\fINAME\\fR",
        "With \\fB\\-\\-screenshot\\fR: only the states whose name contains "
        "\\fINAME\\fR.",
        ".SH ENVIRONMENT",
        ".TP",
        "\\fBDRIVESALVAGE_GUI_VENDOR\\fR",
        "Use only drives with this INQUIRY vendor.",
        ".TP",
        "\\fBDRIVESALVAGE_GUI_DRIVES\\fR",
        "Use only these device nodes (colon-separated).",
        ".SH FILES",
        ".TP",
        "\\fI$XDG_CONFIG_HOME/drivesalvage/settings.json\\fR",
        "Settings.",
        ".TP",
        "\\fI$XDG_STATE_HOME/drivesalvage/jobs.jsonl\\fR",
        "The index of jobs; each job's \\fIworklog.txt\\fR and "
        "\\fIworklog.jsonl\\fR are kept in its output folder.",
        ".TP",
        "\\fI/usr/libexec/drivesalvage/drivesalvage\\-helper\\fR",
        "The drive-state helper, started through \\fBpkexec\\fR(1) only for the "
        "opt-in drive settings that need root (action "
        "\\fIorg.drivesalvage.drive\\-state\\fR).",
        ".SH SEE ALSO",
        "\\fBdrivesalvage\\fR(1), \\fI/usr/share/doc/drivesalvage/HANDBOOK.md\\fR, "
        "\\fI/usr/share/doc/drivesalvage/GUI.md\\fR",
    ]) + "\n"


def write(out_dir: str, name: str, text: str) -> None:
    path = os.path.join(out_dir, name)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)
    with open(path, "rb") as src, open(path + ".gz", "wb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, compresslevel=9, mtime=0) as gz:
            gz.write(src.read())


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("binary")
    ap.add_argument("out_dir")
    ap.add_argument("--date", help="page date (default: SOURCE_DATE_EPOCH or today)")
    a = ap.parse_args()
    date = a.date
    if not date:
        epoch = os.environ.get("SOURCE_DATE_EPOCH")
        when = (
            datetime.datetime.fromtimestamp(int(epoch), datetime.timezone.utc)
            if epoch
            else datetime.datetime.now(datetime.timezone.utc)
        )
        date = when.strftime("%Y-%m-%d")
    os.makedirs(a.out_dir, exist_ok=True)
    cli, version = cli_page(a.binary, date)
    write(a.out_dir, "drivesalvage.1", cli)
    write(a.out_dir, "drivesalvage-gui.1", gui_page(version, date))
    return 0


if __name__ == "__main__":
    sys.exit(main())
