// SPDX-License-Identifier: GPL-3.0-or-later
//! LTFS: files of a Linear Tape File System volume read with
//! `drivesalvage tape read`.
//!
//! An LTFS volume has two partitions, each starting with an ANSI VOL1
//! label and an XML LTFS label; every index is an XML document in a tape
//! file of its own. File data lives in extents: a partition, a start block
//! (logical block number, where every filemark also counts as a block), a
//! byte offset in that block and a byte count. Give this module the folder
//! `tape read` wrote for one partition (and optionally the other
//! partition's folder): it finds the newest index that parses, maps every
//! extent onto the tape files' images using the block layout of the read
//! report, and reads each file with per-file damage from the blocks that
//! could not be read.
//!
//! Provenance: written from the SNIA "Linear Tape File System (LTFS)
//! Format Specification" version 2.5 (public): 5 (volume layout, partitions,
//! label and index constructs, filemarks), 7 (the XML label and index
//! schema: `ltfslabel`, `ltfsindex`, `generationnumber`, `location`,
//! `directory`, `file`, `extentinfo`/`extent`, `extendedattributes`,
//! `symlink`, percent-encoded names) and ANSI X3.27 / ISO 1001 for the VOL1
//! label. No LTFS implementation source was read; synthetic volumes built
//! to the specification test it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use drivesalvage_discfs::BadRanges;

use crate::input::Input;
use crate::tape::{self, BlockRun, TapeFile, TapeReport};
use crate::{Error, Kind, Member, Options, Progress, Report, Sink};

/// Largest index read into memory.
const MAX_INDEX: u64 = 256 << 20;

/// An extent of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extent {
    /// Offset in the file.
    pub file_offset: u64,
    /// Partition letter.
    pub partition: String,
    /// First logical block.
    pub start_block: u64,
    /// Offset in the first block.
    pub byte_offset: u64,
    /// Bytes.
    pub byte_count: u64,
}

/// A file or directory of the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Path from the volume root.
    pub path: String,
    /// Directory.
    pub dir: bool,
    /// Length.
    pub length: u64,
    /// Modification time.
    pub mtime: Option<i64>,
    /// Read-only.
    pub readonly: bool,
    /// Symlink target.
    pub symlink: Option<String>,
    /// Extents.
    pub extents: Vec<Extent>,
    /// Extended attributes (name, value bytes).
    pub xattrs: Vec<(String, usize)>,
}

/// A parsed index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    /// Generation.
    pub generation: u64,
    /// Partition the index was written to.
    pub partition: Option<String>,
    /// Its start block.
    pub start_block: Option<u64>,
    /// Update time.
    pub updatetime: Option<String>,
    /// Every file and directory below the root.
    pub nodes: Vec<Node>,
}

/// The LTFS label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    /// Block size.
    pub blocksize: u64,
    /// Index partition letter.
    pub index: String,
    /// Data partition letter.
    pub data: String,
}

fn opts<'a>() -> roxmltree::ParsingOptions<'a> {
    roxmltree::ParsingOptions {
        allow_dtd: false,
        nodes_limit: 50_000_000,
        ..Default::default()
    }
}

fn child<'a, 'i>(n: roxmltree::Node<'a, 'i>, name: &str) -> Option<roxmltree::Node<'a, 'i>> {
    n.children().find(|c| c.has_tag_name(name))
}

fn text(n: roxmltree::Node<'_, '_>, name: &str) -> Option<String> {
    child(n, name).map(|c| c.text().unwrap_or("").trim().to_string())
}

fn num(n: roxmltree::Node<'_, '_>, name: &str) -> Option<u64> {
    text(n, name).and_then(|s| s.parse().ok())
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = (b[i + 1] as char).to_digit(16);
            let l = (b[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (h, l) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn name_of(n: roxmltree::Node<'_, '_>) -> String {
    let Some(c) = child(n, "name") else {
        return String::new();
    };
    let t = c.text().unwrap_or("");
    let t = if c.attribute("percentencoded") == Some("true") {
        percent_decode(t)
    } else {
        t.to_string()
    };
    // One path component.
    t.replace(['/', '\0'], "_")
}

/// Parse an LTFS label (`<ltfslabel>`).
pub fn parse_label(xml: &str) -> Option<Label> {
    let doc = roxmltree::Document::parse_with_options(xml, opts()).ok()?;
    let r = doc.root_element();
    if !r.has_tag_name("ltfslabel") {
        return None;
    }
    let parts = child(r, "partitions")?;
    Some(Label {
        blocksize: num(r, "blocksize").unwrap_or(524288),
        index: text(parts, "index").unwrap_or_else(|| "a".into()),
        data: text(parts, "data").unwrap_or_else(|| "b".into()),
    })
}

/// Parse an LTFS index (`<ltfsindex>`).
pub fn parse_index(xml: &str) -> Result<Index, String> {
    let doc = roxmltree::Document::parse_with_options(xml, opts()).map_err(|e| e.to_string())?;
    let r = doc.root_element();
    if !r.has_tag_name("ltfsindex") {
        return Err("not an LTFS index".into());
    }
    let loc = child(r, "location");
    let mut idx = Index {
        generation: num(r, "generationnumber").ok_or("no generation number")?,
        partition: loc.and_then(|l| text(l, "partition")),
        start_block: loc.and_then(|l| num(l, "startblock")),
        updatetime: text(r, "updatetime"),
        nodes: Vec::new(),
    };
    let root = child(r, "directory").ok_or("no root directory")?;
    // Walk without recursion (hostile nesting).
    let mut stack: Vec<(roxmltree::Node<'_, '_>, String)> = vec![(root, String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let Some(contents) = child(dir, "contents") else {
            continue;
        };
        for c in contents.children().filter(|c| c.is_element()) {
            let name = name_of(c);
            if name.is_empty() || name == "." || name == ".." {
                continue;
            }
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let mtime = text(c, "modifytime").and_then(|t| crate::time::iso8601(&t));
            let readonly = text(c, "readonly").as_deref() == Some("true");
            let mut xattrs = Vec::new();
            if let Some(xa) = child(c, "extendedattributes") {
                for x in xa.children().filter(|x| x.has_tag_name("xattr")) {
                    let k = text(x, "key").unwrap_or_default();
                    let v = text(x, "value").unwrap_or_default();
                    xattrs.push((k, v.len()));
                }
            }
            if c.has_tag_name("directory") {
                idx.nodes.push(Node {
                    path: path.clone(),
                    dir: true,
                    length: 0,
                    mtime,
                    readonly,
                    symlink: None,
                    extents: Vec::new(),
                    xattrs,
                });
                stack.push((c, path));
            } else if c.has_tag_name("file") {
                let mut extents = Vec::new();
                if let Some(ei) = child(c, "extentinfo") {
                    for e in ei.children().filter(|e| e.has_tag_name("extent")) {
                        extents.push(Extent {
                            file_offset: num(e, "fileoffset").unwrap_or(0),
                            partition: text(e, "partition").unwrap_or_default(),
                            start_block: num(e, "startblock").unwrap_or(0),
                            byte_offset: num(e, "byteoffset").unwrap_or(0),
                            byte_count: num(e, "bytecount").unwrap_or(0),
                        });
                    }
                }
                extents.sort_by_key(|e| e.file_offset);
                idx.nodes.push(Node {
                    path,
                    dir: false,
                    length: num(c, "length").unwrap_or(0),
                    mtime,
                    readonly,
                    symlink: text(c, "symlink").filter(|s| !s.is_empty()),
                    extents,
                    xattrs,
                });
            }
        }
    }
    Ok(idx)
}

/// One tape file mapped to logical blocks.
struct FileMap {
    input: Input,
    first_block: u64,
    blocks: u64,
    runs: Vec<BlockRun>,
}

/// One partition's `tape read` folder.
struct Partition {
    dir: PathBuf,
    report: TapeReport,
    files: Vec<FileMap>,
}

fn first_blocks(r: &TapeReport) -> Vec<u64> {
    let mut out = Vec::new();
    let mut next = r.start_position.unwrap_or(0);
    for f in &r.files {
        let b = f.first_position.unwrap_or(next);
        out.push(b);
        // The filemark after the file is a block too.
        next = b + f.blocks + 1;
    }
    out
}

fn open_partition(dir: &Path) -> Result<Partition, String> {
    let report = tape::load(dir)?;
    let firsts = first_blocks(&report);
    let mut files = Vec::new();
    for (f, first) in report.files.iter().zip(firsts) {
        if f.image.contains('/') || f.image.contains('\\') || f.image.starts_with('.') {
            return Err(format!("{}: odd image name {:?}", dir.display(), f.image));
        }
        let p = dir.join(&f.image);
        let input =
            Input::open(&p, &BadRanges::new()).map_err(|e| format!("{}: {e}", p.display()))?;
        files.push(FileMap {
            input,
            first_block: first,
            blocks: f.blocks,
            runs: tape::layout(f),
        });
    }
    Ok(Partition {
        dir: dir.to_path_buf(),
        report,
        files,
    })
}

/// The folder looks like an LTFS tape read: a report and an LTFS label.
pub fn is_ltfs_dir(dir: &Path) -> bool {
    let Ok(r) = tape::load(dir) else {
        return false;
    };
    r.files.iter().take(4).any(|f| {
        let p = dir.join(&f.image);
        std::fs::File::open(&p)
            .ok()
            .and_then(|mut fh| {
                use std::io::Read;
                let mut b = vec![0u8; 4096];
                let n = fh.read(&mut b).ok()?;
                b.truncate(n);
                Some(
                    String::from_utf8_lossy(&b).contains("<ltfslabel")
                        || (b.starts_with(b"VOL1") && b.get(24..28) == Some(b"LTFS")),
                )
            })
            .unwrap_or(false)
    })
}

fn file_text(fm: &FileMap, max: u64) -> Option<String> {
    let n = fm.input.len().min(max);
    let b = fm.input.read_prefix(0, n as usize).ok()?;
    Some(String::from_utf8_lossy(&b).into_owned())
}

fn is_xml_of(fm: &FileMap, tag: &str) -> bool {
    let b = fm.input.read_prefix(0, 4096).unwrap_or_default();
    let s = String::from_utf8_lossy(&b);
    s.trim_start().starts_with("<?xml") && s.contains(tag)
}

/// Per-block sizes derived from the index for files whose report has no
/// block layout and mixed block sizes.
fn derived_layout(
    f: &TapeFile,
    first: u64,
    extents: &[&Extent],
    blocksize: u64,
) -> Option<Vec<BlockRun>> {
    if blocksize == 0 {
        return None;
    }
    let mut short: BTreeMap<u64, u64> = BTreeMap::new();
    let mut full: Vec<(u64, u64)> = Vec::new();
    for e in extents {
        let span = e.byte_offset + e.byte_count;
        let nb = span.div_ceil(blocksize).max(1);
        let last = e.start_block + nb - 1;
        if nb > 1 {
            full.push((e.start_block, last));
        }
        let used = span - (nb - 1) * blocksize;
        let s = short.entry(last).or_insert(0);
        *s = (*s).max(used);
    }
    full.sort_unstable();
    let is_full = |g: u64| {
        let i = full.partition_point(|r| r.1 <= g);
        full.get(i).is_some_and(|r| r.0 <= g)
    };
    let bad: std::collections::BTreeSet<u64> =
        f.bad_blocks.iter().map(|b| b.block_in_file).collect();
    let mut runs: Vec<BlockRun> = Vec::new();
    let mut img = 0u64;
    for j in 0..f.blocks {
        let g = first + j;
        let size = match short.get(&g) {
            Some(&s) if !is_full(g) => s,
            _ => blocksize,
        };
        let image = if bad.contains(&j) { None } else { Some(img) };
        if image.is_some() {
            img += size;
        }
        match runs.last_mut() {
            Some(l)
                if l.size == size
                    && l.image.is_some() == image.is_some()
                    && (image.is_none() || l.image.map(|a| a + l.count * l.size) == image) =>
            {
                l.count += 1
            }
            _ => runs.push(BlockRun {
                first: j,
                count: 1,
                size,
                image,
                exact: image.is_some(),
            }),
        }
    }
    (img == f.bytes).then_some(runs)
}

impl Partition {
    fn locate(&self, block: u64) -> Option<(&FileMap, &BlockRun, u64)> {
        let i = self
            .files
            .partition_point(|f| f.first_block + f.blocks <= block);
        let f = self.files.get(i)?;
        if block < f.first_block {
            return None;
        }
        let j = block - f.first_block;
        let k = f.runs.partition_point(|r| r.first + r.count <= j);
        let r = f.runs.get(k)?;
        (r.first <= j).then_some((f, r, j - r.first))
    }
}

/// Read an LTFS volume from a `tape read` folder.
pub fn read(
    dir: &Path,
    opts: &Options,
    sink: &mut dyn Sink,
    report: &mut Report,
) -> Result<(), Error> {
    report.format = "ltfs".into();
    report.input = dir.display().to_string();
    let mut parts = vec![open_partition(dir)?];
    if let Some(o) = &opts.ltfs_other {
        parts.push(open_partition(o)?);
    }
    for p in &parts {
        for f in &p.report.files {
            report.input_bytes += f.bytes;
            let (usual, _) = tape::usual_size(f);
            report.missing_bytes += usual * f.bad_blocks.len() as u64;
        }
    }
    // The label.
    let mut label = None;
    for p in &parts {
        for fm in p.files.iter().take(4) {
            if is_xml_of(fm, "<ltfslabel") {
                if let Some(l) = file_text(fm, 1 << 20).and_then(|t| parse_label(&t)) {
                    label = Some(l);
                }
            }
        }
    }
    let label = label.unwrap_or_else(|| {
        report.notes.push(
            "no readable LTFS label: assuming partitions a (index) and b (data) and 512 KiB blocks"
                .into(),
        );
        Label {
            blocksize: 524288,
            index: "a".into(),
            data: "b".into(),
        }
    });
    // Indexes.
    let mut found: Vec<(Index, usize, String)> = Vec::new();
    for (pi, p) in parts.iter().enumerate() {
        for (fi, fm) in p.files.iter().enumerate() {
            if !is_xml_of(fm, "<ltfsindex") {
                continue;
            }
            let where_ = format!("{}/{}", p.dir.display(), p.report.files[fi].image);
            if fm.input.len() > MAX_INDEX {
                report
                    .notes
                    .push(format!("{where_}: index too large, skipped"));
                continue;
            }
            let bad = !p.report.files[fi].bad_blocks.is_empty();
            match file_text(fm, MAX_INDEX).map(|t| parse_index(&t)) {
                Some(Ok(ix)) => {
                    if bad {
                        report.notes.push(format!(
                            "{where_}: index generation {} parsed although the file has bad blocks",
                            ix.generation
                        ));
                    }
                    found.push((ix, pi, where_));
                }
                Some(Err(e)) => report.notes.push(format!(
                    "{where_}: an index that does not parse{}: {e}",
                    if bad { " (it has bad blocks)" } else { "" }
                )),
                None => {}
            }
        }
    }
    if let Some(x) = &opts.ltfs_index {
        let meta = std::fs::metadata(x).map_err(|e| Error(format!("{}: {e}", x.display())))?;
        if meta.len() > MAX_INDEX {
            return Err(Error(format!("{}: too large for an index", x.display())));
        }
        let t = std::fs::read(x).map_err(|e| Error(format!("{}: {e}", x.display())))?;
        let ix = parse_index(&String::from_utf8_lossy(&t))
            .map_err(|e| Error(format!("{}: {e}", x.display())))?;
        found.clear();
        found.push((ix, usize::MAX, x.display().to_string()));
    }
    // Which letter each folder is: from the indexes written there.
    let mut letters: Vec<Option<String>> = vec![None; parts.len()];
    for (ix, pi, _) in &found {
        if *pi < parts.len() {
            if let Some(l) = &ix.partition {
                letters[*pi].get_or_insert(l.clone());
            }
        }
    }
    if letters[0].is_none() {
        let other = letters.get(1).cloned().flatten();
        letters[0] = Some(if other.as_deref() == Some(label.data.as_str()) {
            label.index.clone()
        } else {
            label.data.clone()
        });
    }
    if parts.len() > 1 && letters[1].is_none() {
        letters[1] = Some(if letters[0].as_deref() == Some(label.data.as_str()) {
            label.index.clone()
        } else {
            label.data.clone()
        });
    }
    found.sort_by_key(|(ix, _, _)| ix.generation);
    let Some((index, _, from)) = found.pop() else {
        return Err(Error(format!(
            "{}: no readable LTFS index (give one with --index FILE, or the other partition's \
             folder with --ltfs-other DIR)",
            dir.display()
        )));
    };
    for (ix, _, w) in &found {
        report
            .notes
            .push(format!("older index generation {} in {w}", ix.generation));
    }
    report.variant = Some(format!(
        "index generation {}{}",
        index.generation,
        index
            .updatetime
            .as_ref()
            .map(|t| format!(", {t}"))
            .unwrap_or_default()
    ));
    report.notes.push(format!("index from {from}"));

    // Refine block layouts that are guesses.
    for (pi, p) in parts.iter_mut().enumerate() {
        let letter = letters[pi].clone().unwrap_or_default();
        let exts: Vec<&Extent> = index
            .nodes
            .iter()
            .flat_map(|n| n.extents.iter())
            .filter(|e| e.partition == letter)
            .collect();
        let firsts = first_blocks(&p.report);
        for (fi, fm) in p.files.iter_mut().enumerate() {
            let tf = &p.report.files[fi];
            if tf.block_runs.is_empty() && tf.block_sizes.len() > 1 {
                match derived_layout(tf, firsts[fi], &exts, label.blocksize) {
                    Some(r) => fm.runs = r,
                    None => report.notes.push(format!(
                        "{}: block sizes vary and the report has no block layout: positions \
                         in this tape file are a guess",
                        tf.image
                    )),
                }
            }
        }
    }

    let total = report.input_bytes;
    for (n, node) in index.nodes.iter().enumerate() {
        if sink.cancelled() {
            report.complete = false;
            report.notes.push("interrupted".into());
            break;
        }
        if report.members.len() as u64 >= opts.limits.max_members {
            report.complete = false;
            report.notes.push(format!(
                "stopped at the limit of {} members",
                opts.limits.max_members
            ));
            break;
        }
        if n % 16 == 0 {
            sink.progress(Progress {
                done: 0,
                total,
                members: n as u64,
            });
        }
        let kind = if node.dir {
            Kind::Dir
        } else if node.symlink.is_some() {
            Kind::Symlink
        } else {
            Kind::File
        };
        let mut m = Member::new(node.path.clone(), kind);
        m.mtime = node.mtime;
        m.mode = match kind {
            Kind::Dir => 0o755,
            _ if node.readonly => 0o444,
            _ => 0o644,
        };
        m.link = node.symlink.clone();
        m.size = if kind == Kind::File { node.length } else { 0 };
        m.offset = node.extents.first().map_or(0, |e| e.start_block);
        for (k, len) in &node.xattrs {
            m.notes
                .push(format!("extended attribute {k} ({len} bytes)"));
        }
        let want = sink.begin(&m);
        if kind == Kind::File {
            if let Err(e) = read_file(&parts, &letters, node, &mut m, sink, want, label.blocksize) {
                report.notes.push(format!("extraction stopped: {e}"));
                report.complete = false;
                m.settle();
                sink.end(&m);
                report.members.push(m);
                break;
            }
        }
        m.settle();
        sink.end(&m);
        report.members.push(m);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn read_file(
    parts: &[Partition],
    letters: &[Option<String>],
    node: &Node,
    m: &mut Member,
    sink: &mut dyn Sink,
    want: bool,
    blocksize: u64,
) -> Result<(), String> {
    let mut buf = vec![0u8; 1 << 20];
    for e in &node.extents {
        let end = e.file_offset.saturating_add(e.byte_count).min(node.length);
        if e.file_offset >= end {
            continue;
        }
        let Some(pi) = letters
            .iter()
            .position(|l| l.as_deref() == Some(e.partition.as_str()))
        else {
            m.damage(e.file_offset, end);
            if !m.notes.iter().any(|n| n.starts_with("data on partition")) {
                m.notes.push(format!(
                    "data on partition {} (not given: --ltfs-other DIR)",
                    e.partition
                ));
            }
            continue;
        };
        let part = &parts[pi];
        let mut fo = e.file_offset;
        let mut block = e.start_block;
        let mut boff = e.byte_offset;
        while fo < end {
            if sink.cancelled() {
                return Err("interrupted".into());
            }
            let Some((fm, run, k)) = part.locate(block) else {
                m.damage(fo, end);
                m.notes.push(format!(
                    "block {block} of partition {} was not read",
                    e.partition
                ));
                break;
            };
            let size = if run.size == 0 { blocksize } else { run.size };
            if boff >= size {
                m.damage(fo, end);
                m.notes.push(format!(
                    "extent does not fit the block layout at block {block}"
                ));
                break;
            }
            let take = (size - boff).min(end - fo);
            match run.image {
                None => m.damage(fo, fo + take),
                Some(img) => {
                    let mut at = img + k * run.size + boff;
                    let mut left = take;
                    let mut o = fo;
                    while left > 0 {
                        let n = (left as usize).min(buf.len());
                        let got = fm
                            .input
                            .read_at(at, &mut buf[..n])
                            .map_err(|e| e.to_string())?;
                        if got == 0 {
                            m.damage(o, o + left);
                            break;
                        }
                        if want {
                            sink.data(o, &buf[..got])?;
                        }
                        at += got as u64;
                        o += got as u64;
                        left -= got as u64;
                    }
                }
            }
            fo += take;
            block += 1;
            boff = 0;
        }
    }
    Ok(())
}
