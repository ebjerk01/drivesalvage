# drivesalvage-gui: the desktop app

`crates/gui` builds `drivesalvage-gui`, the desktop app of drivesalvage
(Slint), shown in the app grid as **Drivesalvage**
(`/usr/bin/drivesalvage-gui`, app ID `org.drivesalvage.Backup`,
`man drivesalvage-gui`). Its pages: Disc backup, Audio CD, Disc library,
File backup, Disk rescue, Files, Diagnose, Images, Salvage, Data tapes &
archives, Create image,
Burn, Error correction, Virtual drives, Drives, Work log, Tape capture,
Settings and About. How to use each page: [HANDBOOK.md](HANDBOOK.md);
this file is the developer's view.

The app logic is the toolkit-free `crates/appcore` (its README.md): the
Disc backup page drives appcore's drive worker (`appcore::backup`), so a
backup made here is the same job as `crates/appcore/examples/backup.rs`,
with the same job folder, work log, job index entry, image, map, checksum
and file report. `crates/gui` holds only the Slint UI, the page state
machines and a thin adapter. Settings, the job index and work logs keep
the paths and formats of 1.0.0-rc1 and rc2, whose desktop app was a GTK 4
app (`drivesalvage-ui`, removed after rc3; see History below).

## Pages

| Page | What it does (all through appcore) |
| --- | --- |
| Disc backup | one disc to an image with map, checksum and file report |
| Audio CD | secure rip (`appcore::audio`): drive, read offset from the drive database or manual, mode burst / test & copy / paranoid, FLAC or WAV, AccurateRip; track list with CD-TEXT and, only when turned on, MusicBrainz names (`appcore::audio_names`; when several releases match, a chooser picks one); live per-track progress, a sector map (re-read sectors show as retried, failed reads and suspicious ranges as unreadable; C2 errors show up as the re-reads they cause), per-track results with test/copy CRCs, a problems view with "Verify files" |
| Disc library | batch console: one card per drive (light, disc, step, progress) and the queue of discs (`appcore::library::BatchView`); batch settings (drives, preset, duplicates, copy protection, limits, name; save the settings as a preset or delete one); a retry batch of only the discs that need another pass; a live sector map when one drive reads;  the catalogue with search and each disc's last bit-rot check (`appcore::library_view`); a disc's title and notes edited; the HTML catalogue exported and the catalogue rebuilt; batch reports; the library check (`appcore::library_check`); the background service's status when it runs (`appcore::service_client`), with its controls: run the batch in the service, pause or resume intake, stop the service's batch (asks first), stop a drive, eject |
| Drives | every optical drive and disk: model, firmware, capabilities, drive database match, health, the connection from the host controller to the device; read-only probes |
| Work log | the job index with filters and search, each job's work log, its folder |
| Disk rescue | a failing disk (or an image file) into a job folder with its map (`appcore::rescue`): the disk list with SMART for the selected disk (`appcore::disks`; ATA, NVMe, SCSI as appcore reads them), destination folder and name or an earlier rescue to continue, read options (extra passes, no scrape, reverse, direct, wait for a disk that drops out, read timeout), the safety checks re-run after every change (same disk, ZFS member, system disk, free space: appcore's dry run) with the allow switches, the live sector map, the events, the summary and "Browse files" |
| Files | partitions and files with intact / damaged / deleted ratings, search, deleted files on demand, a preview of the selected intact photo (`appcore::sources::photo_preview`), copy the selection, the rows marked with Space, or everything into a new or empty folder (`appcore::diskfiles`). Entry points (`appcore::sources`): disk images and rescued disks with their map, `.dsvol` RAID/LVM volumes, qcow2 / VMDK / VDI / E01 / VHD(X); a ZFS pool from its disks' images with the txg to read (rewind), the dataset or snapshot (encrypted datasets are reported, not read; a volume is copied out as a disk image, then read); Android images (super with slot A/B, sparse, EROFS, F2FS; FBE/FDE reported, not decrypted) |
| Diagnose | a drive or disk, or saved identify / log / smartctl reports (`appcore::diagnose`): state, findings, what is still recoverable, next steps with their command lines, what not to do, firmware notes, the whole report as selectable text and Copy report, and the next step's page with the device chosen |
| Images | open a disc image (`appcore::images`): layout, map, files with intact / damaged / lost and a filter (`appcore::damage`); extract intact or all files, convert (with header repair), verify, hashes, a DAT check, a redumper import; new files always get new names; "Salvage partial files" hands the image to Salvage |
| Salvage | partial-file salvage of an image with its map (`appcore::salvage`): every damaged file decoded as far as it goes, with previews and shortened copies, optionally the intact files and a PhotoRec carve |
| Data tapes & archives | two tabs. Read a tape: the SCSI tape drives (`appcore::datatape`; sysfs, the device filter applies), the drive's identity, cartridge, density and TapeAlert flags (log page 12h only, never 2Eh), the read options of `tape read` (folder, retries, bad blocks in a row, tape files, buffer, variable blocks), the read as a logged job with live counts (tape files, blocks, data, bad blocks), stop asks first, the tape files with their format and an Open button each (an MTF or LTFS tape opens as a whole); rewind, load, unload and "Rewind first" only with **Allow tape motion** (off by default, explained on the page). Archives: open an archive, an NTBackup / Backup Exec `.bkf`, a tape read folder or a `file-NNNN.bin` with its mapfile (`appcore::archives` over `drivesalvage-unpack`); what it is, its MTF backup sets (encrypted and password-protected sets listed and explained, never decrypted), **Add next tape/file…** for a backup that spans media; the member tree with intact / damaged / lost / encrypted / unsupported, a filter, marks (Space), the damaged byte ranges of the selected member; extract the chosen members or all into a new folder (damaged ones only when asked, with zeros and a note), Open folder. Nothing is ever written to a tape |
| File backup | saved backup jobs (`appcore::filebackup` over `drivesalvage-fbackup`) with their health (ok, partial, failed, stopped, missed, never, running); Run now with progress and a verdict; the snapshots of the selected job and a browser of a snapshot's folders; restore a whole snapshot or one file or folder into a new or empty folder (damaged files named); check (quick or full) with repair; retention: dry run first (keep/remove per snapshot with the reason), then prune after a question, and the rules saved as the job's own;  the schedule switch (a systemd user timer, off by default); a new job, edit a job (sources, repository, leave-out patterns), delete a job (asks first; the repository and its snapshots are kept) |
| Create image | a folder mastered into an ISO 9660 / Joliet / Rock Ridge / UDF image (`appcore::images`, `drivesalvage-master`): level, UDF version and bridge, El Torito BIOS/UEFI boot images you supply, hybrid MBR/GPT, a fixed date, ISO or BIN/CUE; a live preview of the layout; progress with a percentage; an existing file is never overwritten; "Burn this image" |
| Burn | an image, a folder or an audio CD (CUE/BIN with audio tracks) to a disc, or an image to a USB stick (`appcore::burn`): the dry run first (drive and medium checks, the plan, whether the disc must be erased), speed, test write (simulation), erase, multisession, read back and compare, write offset from the drive database or a number; the write needs Writing on in Settings (when it is off a "Writing is turned off" banner opens that setting), the identity typed exactly (a live ✓/✗ under the field) and a question; what is overwritten is a red row with the device and size in bold, and the write button names them ("Overwrite /dev/sdx (16.0 GB)…"); progress, stop (asks first), the verify verdict. Tests use the demo backend only |
| Error correction | ECC files for images (`appcore::ecc`): verify, repair to a new file (the image is never changed), protect (create `IMAGE.ecc`, low / normal / high), augment for a disc, repair a recovery project; live steps, stop (asks first), verdict and details. Folders are not supported by the ECC format |
| Virtual drives | the vdrive daemon's drives and data views (`appcore::vdrives`): add an image or project (replaying damage off by default), change disc, eject or close, remove (asks first); open a data track's files; start and stop the service, start at login; the list kept current every two seconds while the page is shown; errors in plain words |
| Tape capture | a DV camcorder over FireWire (`appcore::tape`): the camera's state (no FireWire card, no camera, no access with the udev fix and Copy commands, connected, simulated), tape status and transport, capture settings, live capture with scenes, stop (asks first), recover damaged frames, MP4 copies, open an earlier project; `DRIVESALVAGE_UI_DV_SIM` uses the simulator |
| Settings | every setting (`appcore::settings`), saved at once, in four tabs: General (reduce motion, the colour scheme, notifications, the language slot), Jobs (Disc backup, Disk rescue, Audio CD, Disc library and its background service), Alerts (desktop, ntfy, webhook, e-mail, passwords and tokens kept in the secrets file; save and a test alert, `appcore::alerts`), Opt-in (the grey preservation options, drive speed and retries, writing, whether the drive-state helper and pkexec are installed): each marked "off by default" |
| About | version, licence (GPL-3.0-or-later; Slint under GPL-3.0), the project page, every third-party crate with its licence text (from `THIRD-PARTY-LICENSES.md`, searchable), and a diagnostics bundle: a new folder of plain-text facts (version and system, settings with secret-looking keys blanked, which alert channels are on, the drives, the last jobs; `appcore::diagnostics`) |

Each page has a toolkit-free state machine (`src/audio.rs`,
`src/library.rs`, `src/drives.rs`, `src/worklog.rs`, `src/rescue.rs`,
`src/files.rs`, `src/diagnose.rs`, `src/images.rs`, `src/salvage.rs`,
`src/burn.rs`, `src/create.rs`, `src/ecc.rs`, `src/vdrives.rs`,
`src/tape.rs`, `src/fbackup.rs`, `src/prefs.rs`, `src/about.rs`,
`src/archives.rs` with `src/archtree.rs`) and
glue in `src/pages/` that fills its Slint global (`ui/pagestate.slint`,
`ui/pagestate2.slint`, `ui/pagestate3.slint`, `ui/pagestate4.slint`).
Engine work runs on worker
threads behind the `backend::pages::Pages`, `backend::pages_b::PagesB`,
`backend::pages_c::PagesC` and `backend::pages_d::PagesD` traits (real:
`appcore_pages.rs`, `appcore_pages_b.rs`, `appcore_pages_c.rs`,
`appcore_pages_d.rs`; demo: `demo_pages.rs`,
`demo_audio.rs`, `demo_library.rs`, `demo_pages_b.rs`,
`demo_pages_c.rs`, `demo_pages_d.rs`); results come back
through a mailbox drained on the UI thread, job events in batches of at
most ~12 a second (`src/pages/kit_b.rs`). Ctrl+Return starts and Ctrl+.
stops the page's job (a running job asks first), F5 reads the page's data
again. File and folder choosers use the XDG portal; the pages' setters
(`pages::rescue::set_folder`, `pages::files::open_image` and the like) are
public for tests. Disk rescue lists only disks the device filter allows
(below) and refuses a block device outside its list; Data tapes &
archives does the same for tape drives.

## Build and run

    cargo build -p drivesalvage-gui          # Rust 1.96 or later
    target/debug/drivesalvage-gui            # the app
    target/debug/drivesalvage-gui --demo     # made-up drives and disc, no device I/O
    target/debug/drivesalvage-gui --help

`drivesalvage-gui burn|write-image ...` runs those commands from the app's
own binary (the Burn page runs a confirmed write this way, in a process of
its own), and `drivesalvage-gui vdrive daemon [--detached|--stop]` runs the
vdrive daemon (the Virtual drives page starts it this way), so the app
needs no separate `drivesalvage` binary for either.

Build dependencies on Debian/Ubuntu: `libfontconfig-dev` and `pkg-config`
(the font library is linked). At run time the
Slint winit backend loads xkbcommon, fontconfig/FreeType, the Wayland or X11
client libraries and OpenGL (EGL/GLX) from the system; the package depends
on them (`crates/cli/Cargo.toml`, `[package.metadata.deb]`). Fonts come from the system by family name, nothing is bundled:
`fonts-inter` and `fonts-jetbrains-mono` (recommended by the package),
falling back to Cantarell / Noto Sans / DejaVu Sans and Noto Sans Mono /
DejaVu Sans Mono / Liberation Mono (`src/theme.rs`), the narrowest sans
first (a line of button labels at 14 px: Cantarell 524 px, Noto Sans 561,
Inter 569, DejaVu Sans 606). Every layout is tested with Inter and with
each fallback (below). `DRIVESALVAGE_GUI_FONT_SANS` /
`DRIVESALVAGE_GUI_FONT_MONO` set the families by name instead (screenshots
with a fallback font, or a font of your choice). The folder chooser uses the XDG desktop portal (`rfd`
with its `xdg-portal` backend; no toolkit library).

Which drives the app sees (sysfs, no device I/O):

| Variable | Effect |
| --- | --- |
| `DRIVESALVAGE_GUI_VENDOR` | only drives whose INQUIRY vendor is this (e.g. `DSTEST`) |
| `DRIVESALVAGE_GUI_DRIVES` | only these device nodes, colon-separated |
| `DRIVESALVAGE_GUI_FONT_SANS`, `DRIVESALVAGE_GUI_FONT_MONO` | the font families to use, in place of the first installed of the list above |

The backend refuses a probe, read or eject of any device outside that list.

For tests, appcore reads these (the names keep the `DRIVESALVAGE_UI_`
prefix of rc1 and rc2):

| Variable | Effect |
| --- | --- |
| `DRIVESALVAGE_UI_SYSROOT` | read `sys/` and `dev/` under this fake root (Disk rescue's disk list) |
| `DRIVESALVAGE_UI_VDRIVE_VENDOR` | INQUIRY vendor of new virtual drives (e.g. `DSTEST`) |
| `DRIVESALVAGE_UI_CLI` | the program that runs a confirmed write (default: the app itself) |
| `DRIVESALVAGE_UI_ALERTS_DIR` | where the alert settings and secrets are read and saved |
| `DRIVESALVAGE_UI_DV_SIM=PRESET` | Tape capture without hardware: `--sim PRESET` for every camera command (`demo`, `damaged`, `demo-ntsc`, `hdv`, ...; `:SECONDS` per scene, e.g. `damaged:4`); the page says it is simulated |
| `DRIVESALVAGE_UI_DV_LIST=FILE` | a saved `dv list --json` instead of the FireWire bus (the no-card, no-camera and permission states) |
| `DRIVESALVAGE_UI_TAPE_DIR` | where new tape projects go |

`crates/appcore/examples/backup.rs` runs a disc backup without a window
(`cargo run --example backup -p drivesalvage-appcore -- /dev/sr0 FOLDER LABEL`).

## Layout of the crate

| Path | What |
| --- | --- |
| `ui/theme.slint` | the design tokens (global `Theme`) |
| `ui/components/` | the components (below) |
| `ui/pages/` | one file per page, the component gallery |
| `ui/state.slint` | the globals the Rust side fills (`AppState`, `BackupState`, `GalleryState`) |
| `ui/pagestate.slint` | the other pages' globals (`AudioState`, `LibraryState`, `DrivesState`, `WorklogState`) |
| `ui/pagestate2.slint` | Disk rescue, Files, Images, Salvage and Diagnose (`RescueState`, `FilesState`, `ImagesState`, `SalvageState`, `DiagnoseState`) |
| `ui/pagestate3.slint` | Burn, Error correction, Virtual drives, Tape capture, Create image, Settings, About, File backup (`BurnState` … `FbackupState`) |
| `ui/pagestate4.slint` | Data tapes & archives (`ArchivesState`, `SetView`) |
| `src/pages/` | the other pages' glue, the mailbox, their screenshot states |
| `src/app.rs` | wires the window to the state machine and the worker |
| `src/backup.rs` | the Disc backup state machine (no toolkit) |
| `src/backend/` | `appcore.rs` (real), `demo.rs` (made up), `sysfs.rs` (drive list) |
| `src/runner.rs` | the worker thread; messages come back with `slint::invoke_from_event_loop` |
| `src/map.rs`, `src/mapview.rs` | sector map model and its zoomable view |
| `src/tree.rs` | the file report as a lazily expanded tree |
| `src/shots.rs` | the screenshot harness |

## Design system "console"

A dark recovery console: quiet surfaces, one blue accent for what is
happening now, colour reserved for meaning (the accent is a different hue
from every status colour, so "selected" never reads as "warning"). Components take every colour,
size and font from `Theme`; none is written into a component.

| Token | Value | Use |
| --- | --- | --- |
| `bg` / `panel` / `raised` / `sunken` | #0d0f12 / #15191e / #1c2128 / #0a0c0e | window, panels, cards and inputs, map and log wells |
| `line` / `line-strong` | #2a313a / #3b444f | borders |
| `text` / `text-dim` / `text-faint` | #e7e9ec / #9aa4af / #8a94a0 | text levels |
| `accent` (+ hover, pressed, `on-accent`, tint) | #5aa2f8 (#7ab5fa, #3b88e6, #0a1626, #14243a) | selection, primary action, the drive at work; a selected option is a tint fill, the keyboard focus a ring, so the two never look alike |
| `good` / `warn` / `bad` / `unknown` | #45c27a / #ff9a52 / #ff6b66 / #8e99a6 | semantic states, with tints for badges |
| `danger` / `on-danger` | #b93431 / #fff | buttons that destroy data: overwrite, write or erase a device, prune, remove snapshots, delete ripped tracks. Stop, Cancel and "Delete job…" (which keeps the data) are neutral outlined buttons |
| `map-*` | read #2a8a50, retried #36aec4, not tried #2c333c, pending #ff9a52, unreadable #ff4d4a, gap #6f62a8 | sector map cells |
| `s1` … `s6` | 4, 8, 12, 16, 24, 32 px | spacing |
| `r-sm` / `r-md` / `r-lg` | radii | |
| `t-caption` … `t-display` | 11 … 28 px | type scale |
| `font-sans` / `font-mono` | Inter / JetBrains Mono | set at start from what is installed (or `DRIVESALVAGE_GUI_FONT_SANS` / `_MONO`) |
| `reduced-motion` | bool | stops the spinner, pulsing lights and live map pulse (Settings page toggle, saved as `gui_reduced_motion`) |

A light palette with the same roles (`src/theme.rs`, `LIGHT`: surfaces
#f3f4f6 / #ffffff / #f9fafb / #e9ecef, text #14181d, a darker blue
#1f5fc0 for the accent and focus, darker tones) is applied when Settings
asks for light, or for "Follow the system" on a light desktop (Slint's
`Palette.color-scheme`); `DARK` mirrors the defaults below.

`tests/ui.rs` (`tokens_meet_wcag_aa`) sets each palette in the
compiled UI and checks WCAG 2.2 AA: every text colour and tone on every
surface at 4.5:1, text on filled buttons and badges at 4.5:1, the focus ring
and map states at 3:1 against their background. "Not tried" cells are meant
to recede and are only required to be distinguishable (1.3:1); read and
unreadable cells must also differ in luminance, not only in hue.

### One status vocabulary

Every badge, dot and summary line says the state in the same words, and
which word applies is decided in Rust (`src/status.rs`, unit-tested; the
page state machines call `Status::idle`, `Status::finished` and
`outcome_tone`), never in `.slint`:

| State | Tone | When |
| --- | --- | --- |
| NEEDS INPUT | neutral | something must be chosen before the page can act |
| BLOCKED | warn | the page cannot act (no drive, writing turned off, a refusal) |
| READY | accent | only while the page's primary action is enabled |
| WORKING / STOPPING | accent | a job runs / is ending |
| COMPLETE | good | finished, nothing lost |
| DAMAGED ("Finished with damage") | warn | finished, something unreadable or damaged |
| STOPPED | warn | the user stopped it; what was done is kept |
| FAILED | bad | an error ended it |
| PREVIEW | neutral | a dry run finished; nothing was changed |

A result line takes its colour from the outcome (`line_tone`), so a
damaged result is never green. The Work log rows (`End::Damaged`: the
job's end record says `damaged`), the Images dots and Disk rescue's live
stats and Summary use the same states for the same job.

Questions (`app::Ask`): `Plain`, `Careful` (stop a job, delete a job or
preset: an outlined confirm button) and `Destroys` (a red confirm button:
burning, pruning, stopping a rip that deletes its tracks).

A drive that stops answering shows a persistent banner ("Drive not
answering", the time and command, **Stop waiting**) at the top of the
job's own status panel; on any other page a strip above the page says
the same with "Show the job". Job results stay in the page's result panel.
Toasts are only for confirmations (saved, ejected, copied), and sit over
the sidebar foot (wide) or in the top bar (narrow), never over a control.

### Components

`Button` (primary, secondary, danger, ghost; shortcut hint), `Toggle`,
`Stepper`, `Field`, `FilePicker`, `Badge`, `StatusLight`, `Spinner`,
`ProgressBar` (also indeterminate), `Panel`, `Overline`
(`components/controls.slint`); `DriveCard`; `SectorMap` (custom-drawn grid,
zoom with click/Return/+, out with Backspace/-, reset with 0/Home, arrow
keys move a cursor, hover/cursor describes the cell); `StatGrid`;
`TreeTable` (virtualised: the Rust side fills only the visible window);
`LogConsole` (follows the end until scrolled); `Toast` (with an optional
action button; a toast with an action stays until its cause ends); `Dialog` (modal,
keeps Tab inside, Escape cancels, the safe button has the focus in a
destructive question); `Sidebar`. The gallery page (`--demo`, or
`--gallery`) shows them all. The pages beyond Disc backup add
(`components/pagekit.slint`): `PageTitle`, `PageTab`, `Segmented`,
`Chooser`, `SearchField`, `Banner`, `Subtitle` (a page subtitle that
always takes two lines, so the header never changes height),
`StallBanner`, `PropList`, `HopChain`, `ListPane`
(virtualised two-line rows; Up/Down/PgUp/PgDn/Home/End) and `LogTable`.

Behaviour: every control is reachable with Tab in reading order and shows
a focus ring only for keyboard focus; Return/Space activate; Ctrl+1…9 open
Disc backup, Audio CD, Disc library, Disk rescue, Files, Diagnose, Images,
Salvage and Create image (each sidebar row shows its key), Ctrl+, Settings, Ctrl+O an image, Ctrl+? the
shortcuts, Ctrl+Q quit, F10 the main menu, Ctrl+Return starts and Ctrl+. cancels the page's job, F5 checks the
drives again, F9 opens the page drawer in the narrow layout. Below 760 px
the sidebar becomes a drawer and the page stacks in one scrolling column
(down to 420 px). All sizes are logical pixels, so HiDPI scales cleanly.
Every control has an accessible role and label (AccessKit); progress and
results are live regions.

## Screenshot harness

    drivesalvage-gui --screenshot DIR [--only NAME] [--size WxH]...

renders, with Slint's software renderer and no window or display, the
states `backup-idle`, `backup-reading`, `backup-cancel-confirm`,
`backup-finished-damage`, `backup-error-dialog`, `gallery`, and for each
other page `-idle`, `-working`,
`-problems` and `-error` (`worklog-*`, `drives-*`, `audio-*` plus
`audio-map` and `audio-result`, `library-*` plus `library-catalogue`,
`library-reports`, `library-check` and `library-checking`, `rescue-*` plus
`rescue-summary`, `files-*` plus `files-zfs` and `files-android`,
`images-*` plus `images-map` and `images-report`, `salvage-*`,
`diagnose-*` plus `diagnose-steps`, `burn-*` plus `burn-plan`,
`burn-confirm`, `burn-audio` and `burn-usb`, `create-*` plus `create-empty`
and `create-done`, `ecc-*` plus `ecc-repaired`, `vdrives-*`, `tape-*` plus
`tape-repair`, `tape-nocamera` and `tape-permission`, `fbackup-*` plus
`fbackup-restore`, `fbackup-check`, `fbackup-prune`, `fbackup-new`,
`fbackup-browse`, `fbackup-edit` and `fbackup-delete`, `library-map`,
`library-presets`, `library-notes`, `library-service`, `audio-choose`,
`files-marked`, `app-menu`, `app-shortcuts`, `app-close-guard`, `app-stall`,
`backup-files-filter`, `backup-repair-ecc`, `library-contents`,
`library-read-again`, `library-kind`, `library-duplicates`,
`library-weekly`, `audio-verified`, `salvage-preview`, `files-zvol`,
`backup-light`, `library-light`, `files-light`, `app-stall-elsewhere`,
`burn-usb-match`, `burn-usb-light`, `app-toast`,
`settings-*` plus `settings-general`, `about-*`, `archives-*` plus
`archives-motion`, `archives-nodrive`, `archives-open`, `archives-sets`,
`archives-spanned`, `archives-extracted` and `archives-cannot`; `--only` takes a part of the name) at 1280x800 and 420x800 (or each `--size`,
e.g. `--size 2560x1440 --size 420x2400` for a large window and the whole
narrow column), scale 1 and 2, to `DIR/NAME-WxH@Sx.png`. Demo data only: no device is opened and no file is
written except the PNGs. `scripts/check.sh` renders one state as a smoke
test; `scripts/ui-screenshots.sh TARGET_DIR|BINARY OUT_DIR [NAME]` runs
the harness on a build or an installed binary (the release container test
runs it on the installed package).

## Tests

- `cargo test -p drivesalvage-gui`: the state machine, map, view, tree
  (hostile reports), settings, worker and the appcore adapter (a damaged
  virtual disc backed up, then re-exported through appcore's worker), plus
  `tests/ui.rs` with Slint's testing backend: token contrast, focus order,
  keyboard activation, the dialog focus trap and a demo backup run from
  the keyboard to its result; `tests/pages.rs` drives Work log, Drives,
  Audio CD (rip, sector map, problems, verify; stop asks first) and Disc
  library (batch, catalogue search, reports, library check; stop asks
  first; presets, notes, HTML export, rebuild, a retry batch with the live
  map, the service controls) and the MusicBrainz release chooser from the keyboard with the demo backend; `tests/pages_b.rs` does
  the same for Disk rescue (gates in order, the refusal, a run, stop asks
  first), Files (image, ZFS pool with txg rewind and an encrypted dataset,
  Android, `.dsvol`; tree, search, copy; marks with Space copied together,
  a photo's preview), Images (filter, extract, verify,
  a missing image), Salvage (handed over from Images) and Diagnose (on to
  Disk rescue with the disk chosen; a drive that does not answer; Copy
  report, pasted back to check the clipboard);
  `tests/pages_c.rs` covers Burn (the dry run, the Writing and identity
  gates, a demo write, USB), Create image (never overwrites, on to Burn),
  Error correction, Virtual drives, Tape capture (no FireWire, a demo
  capture with scenes, Copy commands), File backup (run, stop asks first,
  restore into a non-empty folder refused, browse a snapshot and restore
  one file, edit a job, keep rules saved, delete keeps the repository, prune only after a dry run and a question, the
  schedule through the demo backend only), Settings, About, and the links
  Drives → Diagnose → Disc backup and the one-txg rule of Files;
  `tests/pages_d.rs` covers Data tapes & archives: a demo tape read from
  the keyboard (tape motion off by default, Rewind first refused without
  it, the switch reached with Tab), stop asks first, a tape file opened in
  the Archives tab, an NTBackup set that is encrypted (explained, not
  extracted) and spans two files (Add next), marks and extraction, a
  tape read folder that does not open as a whole; then the appcore
  backend on a fake sysfs (a tape drive outside the list refused, tape
  motion refused without the opt-in before anything is opened, the
  vendor filter) and a generated tar listed and extracted for real;
  `tests/parity5.rs` covers the last parity pass from the keyboard: the
  page keys and their hints, the main menu, the shortcuts sheet and
  Ctrl+Q, the close guard and the job-end notification (recorded, not
  sent, in tests), the backup file filter, Open file, Save damaged files
  and Repair with ECC, the library's kinds, thumbnails, contents, Read
  again, Duplicates and the weekly check (the demo backend installs no
  timer), Verify a rip, tape polling, salvage previews, a ZFS volume
  copied out, Show in its folder and the colour scheme;
  `tests/layout.rs` checks that the Disc library's catalogue (the list,
  the disc's record, its contents and buttons) stays inside its panel at
  1280x800, 1366x700, 2560x1440 and in the narrow layout, that every
  page's header (title, buttons) and the top bar stay inside a 420 px
  window in every screenshot state, that every button stays inside its
  panel in every screenshot state at 1366x700 and 420x800, and that Tab keeps the focused
  control in view in every scrolling column of every page at 1366x700
  and 420x700 (Settings on each tab). Each check runs once per font:
  Inter and every installed fallback the app may pick without it (DejaVu
  Sans, Noto Sans, Cantarell), set explicitly, so the result does not
  depend on the build machine's default font; a font that is not
  installed is skipped with a note, and the tests fail when no fallback is
  installed. `DRIVESALVAGE_GUI_LAYOUT_FONTS="DejaVu Sans,Noto Sans"`
  runs only those (e.g. the fallbacks alone). `fallbacks_go_narrowest_first`
  measures a line of button labels in each family and checks that the
  fallback order is narrowest first. CI installs `fonts-inter
  fonts-jetbrains-mono fonts-dejavu-core fonts-noto-core`; `scripts/check.sh`
  says when Inter is missing locally. `panels_fit_and_headers_hold_still` renders every screenshot
  state at 1280x800 and 420x800 and fails if a panel runs past the side
  of the window or a page's header is a different height in another of
  its states (idle against working). `tests/stall.rs` stalls a
  watched mock drive and checks the stall banner, "Stop waiting" (the read
  is abandoned), that no toast is used, that the text names Ctrl+. (not
  Ctrl-C), and that the banner and the stop request go with the stall.
- `scripts/vtest/guitest.sh` (needs vhba and xorriso): a DSTEST virtual
  drive with replayed damage; backup, retry and re-export driven from the
  keyboard with the real backend, limited to that drive; then a two-track
  virtual audio CD ripped and verified through the Audio CD page; then
  (needs mkfs.ext4) an ext4 image file made from a folder is rescued
  through Disk rescue with the real backend (`tests/disk_e2e.rs`; an image
  file, never a disk), opened with "Browse files", and every file copied
  out through Files and compared with the folder; then an error-correction
  file is made for a scratch image through Error correction, the image is
  damaged, verified and repaired to a new file that matches the original
  (`tests/ecc_e2e.rs`); then a File backup job of a scratch folder is run
  and its snapshot restored through File backup (`tests/fbackup_e2e.rs`),
  compared with `diff -r`. No timer is installed and nothing is burned.
- `scripts/vtest/guitapetest.sh` (root, scsi_debug): a simulated tape
  (`ptype=1`, found by its sysfs vendor/model) with three tape files
  written through st; `tests/tape_e2e.rs` then drives Data tapes &
  archives with the real backend, limited to vendor `Linux`: the drive
  identified, tape motion refused until switched on, a rewind, the read
  from the keyboard; the tape files' sizes match `dd` reading the tape.

## History: parity with the GTK app

1.0.0-rc1 and rc2 shipped a GTK 4 + libadwaita app, `drivesalvage-ui`
(`crates/ui`). rc3 made this Slint app the packaged one and the GTK app was
removed after rc3. The table below is the parity check made before the
removal (December 2026): what the GTK app did, page by page, and how the
Slint app does it. Features only the Slint app has (File backup, About,
Data tapes & archives,
ZFS and Android sources in Files, the sector maps of Audio CD and Disc
library, the work-log filters and others) are not listed. The GTK app's
source is in the git history (the 1.0.0-rc3 release).

| Page | Done in Slint | Missing or different in Slint |
| --- | --- | --- |
| App window | sidebar with a drawer on narrow windows; Ctrl+Return, Ctrl+., F5; Ctrl+1…9 open the GTK app's pages in its order (Disc backup, Audio CD, Disc library, Disk rescue, Files, Diagnose, Images, Salvage, Create image; each sidebar row shows its key, File backup has none); Ctrl+, Settings, Ctrl+O open an image, Ctrl+? the shortcuts sheet, Ctrl+Q quit, F10 and the ⋮ button the main menu (Settings, Keyboard shortcuts, About, Quit); closing or quitting while a job runs asks first ("Show the job" / "Keep running"); a desktop notification when a job ends (Settings "notify when a job ends", `drivesalvage-notify` as the GTK app); the Settings colour scheme (system, light, dark); a drive that stops answering (`drivesalvage::stall`) shows as a banner in the job's status panel (or a strip above any other page) with the time so far and **Stop waiting**, which ends the wait as the GTK banner did (the run saves what it has; `appcore::stall`); the banner stays while the stall lasts | the sidebar keeps its own order (File backup 4th) |
| Disc backup | drive, disc, eject, polling; folder, read passes, extract files, eject when finished, the error-correction switch; start, open project, cancel, read damaged areas again, re-export, open folder; live map; verdict; file list with a filter (all, damaged and lost, intact), Open file and Open files folder; Save damaged files… (every file, damaged ones with zeros, into a new folder); Repair with ECC… (an ECC file or the built-in data, then re-export) | — |
| Audio CD | drive, read disc, tracks with CD-TEXT, ISRC, MCN; folder, name, mode, FLAC/WAV, read offset; AccurateRip; MusicBrainz names with a chooser for several releases; live rip, results, open folder; Verify a rip… checks an earlier rip's `NAME.json` | — |
| Disc library | library folder, drives, batch name; presets (apply, save, delete); duplicates, copy protection, limits; start, stop, retry the discs that need another pass; drive cards, live map, queue (a row opens its disc's folder); batch reports (the report opens when a batch ends); catalogue search and filter by kind of file, photo thumbnails; a disc's tracks and files, open an extracted file, Read again for one disc; disc title and notes; Duplicates…; Open library folder; export HTML, rebuild; library check and the weekly check (the same systemd user timer as the GTK app); service: run in the service, intake, stop batch, stop drive, eject; the chip says SERVICE while the service runs a batch | read passes, extract files, minutes per disc and the sound are set in Settings (shared with the GTK app), not repeated on the page: they rarely change per batch and the page is already dense |
| Drives | list, refresh, identity, firmware, SMART health, on to Diagnose | — |
| Work log | jobs, a job's log, only problems, open folder, refresh | — |
| Disk rescue | disks with SMART and marks, an image file instead; folder, name, continue a rescue; every read option; live safety checks and the allow switches; start, cancel, map, open folder, browse the files | — |
| Files | image and map, lost partitions, read files; tree, deleted files, search; photo preview; copy the selection, several marked rows or everything; open folder | — |
| Diagnose | device or saved reports; state, findings, recoverable, next steps, do not, firmware; the next step's page; Copy report | — |
| Images | open an image, "Show in its folder", import a redumper dump; layout, map, files with a filter; extract, convert with repair, verify, hashes, DAT check, on to Salvage | — |
| Salvage | image, map, results folder, PhotoRec; salvage, open folder, carved files; previews shown in the app (in each row and larger for the selected file) and opened outside; a file's shortened copy | — |
| Create image | every mastering option, the live layout preview, create; percentage | — |
| Burn | disc or stick, image or folder; test write, erase, appendable, unmount, read back; the dry run with the drive and disc checks and the identity; Writing gate, typed identity, write, progress, cancel | — |
| Error correction | create, image for burning, verify, repair, repair a project | — |
| Virtual drives | service, start at login; add with replayed damage; change disc, eject, close, remove, open its files, data mounts; live list | — |
| Tape capture | camera state, hints, the udev fix with Copy commands; transport; capture settings, capture, scenes, recover, MP4 copies, projects; tape status and time code read again every two seconds while the page is shown | — |
| Settings | every job and opt-in setting, alerts with a test; the colour scheme applied to this app (a tuned light palette, also checked for WCAG AA); "notify when a job ends" | alerts save with one Save button for all their fields (a deliberate difference of layout, same settings file) |

A ZFS volume (zvol) is copied out on the Files page as a sparse disk image
(`appcore::sources::zfs_copy_volume` over `drivesalvage-zfs`'s
`extract_volume`; damaged blocks as zeros with a `.damage.json` sidecar),
then opened there as an image. The GTK app never offered this.

## Licence

drivesalvage is GPL-3.0-or-later. Slint is offered under GPL-3.0-only, a
royalty-free licence or a commercial licence; drivesalvage-gui uses it under
**GPL-3.0-only**, so the `drivesalvage-gui` binary as a whole is distributed
under GPL-3.0 (version 3 only, which GPL-3.0-or-later code permits). The
other new dependencies (`rfd`, `png`, `fontique`, AccessKit, winit, femtovg
and their dependencies) are MIT, Apache-2.0, BSD, ISC, Zlib or Unicode
licensed; `cargo deny check licenses` (deny.toml) checks every one.
