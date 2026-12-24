# drivesalvage-appcore

The toolkit-free core of the drivesalvage desktop apps. Everything the window
shows or starts that is not drawing a widget lives here: job orchestration
over the `drivesalvage` CLI library and the engine crates, the work log and
job index, settings, and the model, states and texts of every page. The
desktop app (`crates/gui`, binary `drivesalvage-gui`, Slint) is a thin layer
over it.

No GUI toolkit, directly or through features: neither Slint nor any other
toolkit (the guard's list is in the script). `scripts/check-appcore.sh` (run by `scripts/check.sh`)
fails when `cargo tree -p drivesalvage-appcore` contains one. UDisks2 is
reached over D-Bus with `zbus` (blocking API), not gio.

## Module map

| Module | What it holds |
| --- | --- |
| `lib.rs` | Disc backup job (`Job`, `Outcome`, `Phase`, `Update`), work log (`log`, `Active`, panic hook), folders and settings paths, damage verdicts, `run_text` (a CLI command in-process) |
| `backup` | The Disc backup page's drive worker: `Command` in (probe, run, eject), `Message` out, one drive command at a time |
| `task` | The job model: `spawn` work on a worker thread, `Event::Update`/`Event::Done` to a sink, `Handle::cancel`, `background`, the `Running` count |
| `jobs` | Job folders and the shared job index entry of every job |
| `worklog` | Reading the job index and work logs back (Work log page) |
| `settings`, `alerts` | App settings (JSON under `XDG_CONFIG_HOME`), the Alerts form |
| `sectormap`, `damage`, `xa` | Sector map model and deltas, damaged-file rows, unrecovered sectors of raw CD sessions |
| `images`, `ecc`, `salvage`, `diskfiles` | Image, error-correction, salvage and file-system (Files page) jobs |
| `sources` | The Files page's entry points beyond disk images: ZFS pools from member images (txgs, datasets, snapshots, rewind), Android images, and what an input file is |
| `rescue`, `disks`, `diagnose` | Disk rescue jobs, the machine's disks and SMART verdicts, drive diagnosis |
| `audio`, `burn`, `tape`, `vdrives` | Audio CD rip, burn and write-image, DV tape capture, virtual drives |
| `datatape`, `archives` | SCSI data tapes (drive list, identify, `tape read` as a job with live counts, tape motion behind its opt-in) and damaged archives (open with MTF sets and further media, extract chosen members into a new folder) |
| `library`, `library_check`, `service_client` | Disc library batches, the library check, the background service client |
| `udisks` | UDisks2 volume label and eject (zbus) |
| `human`, `clock` | Human wording of sizes, durations and errors; local timestamps |

`examples/` holds `backup` (a disc backup without a window), `demo_data` and
`demo_library` (generated demo data for screenshots and trying the apps).

## Threading model

Every function here is synchronous and may block on I/O: front ends never
call device or file work on their UI thread. Long work runs as a job through
`task::spawn(title, work, sink)`: `work` runs on a worker thread named
`job: TITLE`, polls the cancel flag between steps and reports progress as
`Update`s; the sink receives every `Event::Update` and then exactly one
`Event::Done` (also when the work panics: "Internal error; see the work
log"). The sink runs on the worker thread, so a front end only forwards the
event to its UI thread:

- Slint (`crates/gui/src/runner.rs`): `slint::invoke_from_event_loop`.
- Tests and polling front ends: `task::spawn_channel` (an `mpsc` receiver).

Short reads (probes, listings, previews) use `task::background(work, done)`,
without updates, cancel or a work log. The job's work log is written from
the worker thread (`log`, `Active`, serialised by a process-wide lock);
settings files are replaced atomically (write, then rename), and the job
index and work logs are appended a line at a time.
