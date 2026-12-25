// SPDX-License-Identifier: GPL-3.0-or-later
//! `.tibx` archives (Acronis True Image 2020 and later).
//!
//! The archive header (page type 1, body "ARCH"; from the tibreader notes and
//! our samples): `0x04` header bytes, `0x08` u16 format version (8), `0x0B`
//! encryption algorithm id (ours), `0x188` sequence number (the highest wins;
//! several copies exist), `0x210` first page of this file, and from `0x400` a
//! directory of 19 slots `{u32 length, value padded to 4 bytes}`: 0 the name
//! tree, 1 the data map, 2 the chunk map, 5 the versions (`slices`), 7 the key
//! records, 9 NUL-separated strings (type, -, -, archive GUID, computer,
//! product). See [`meta`], [`tree`], [`view`] and [`crypt`].
//!
//! A header whose trees cannot be read is skipped for the next newest copy.
//!
//! Provenance: the tibreader note `Format-Tibx.md` and the acronis-tib-reader write-up `FORMAT_TIBX.md` (prose and tables only, no source code read), checked and completed on our own samples; see docs/ACRONIS.md.

pub mod crypt;
pub mod meta;
pub mod store;
pub mod tree;
pub mod view;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use serde::Serialize;

use crate::util::be;
use crate::{Error, ErrorKind, Key};
use crypt::{Crypt, PasswordRecord};
use meta::{DiskDesc, NameRec, PartDesc, StreamRef, VersionKind, VersionRec};
pub use store::{is_page, PAGE};
use store::{PageError, Store};
use tree::{Cells, Superblock};
pub use view::{CheckReport, View};
use view::{Extent, Layer, SegInfo};

/// Largest archive header accepted.
const MAX_HEADER: usize = 1 << 20;

/// How to open an archive.
#[derive(Default)]
pub struct OpenOptions<'a> {
    /// The user's password (encrypted archives).
    pub key: Option<&'a Key>,
    /// More files of the archive, given by the user (beyond those found next
    /// to it by name).
    pub extra: Vec<PathBuf>,
}

/// One file of the archive.
#[derive(Debug, Clone, Serialize)]
pub struct FileInfo {
    /// 0 for `NAME.tibx`, N for `NAME-000N.tibx`.
    pub number: u32,
    /// Path.
    pub path: String,
    /// Present.
    pub present: bool,
    /// Bytes.
    pub bytes: u64,
    /// First global page.
    pub first_page: u64,
    /// Placement assumed.
    pub placement_assumed: bool,
}

/// A partition of a backup version.
#[derive(Debug, Clone, Serialize)]
pub struct Partition {
    /// Name inside the archive (`disk1/part2`).
    pub name: String,
    /// N of `partN`.
    pub index: u32,
    /// Bytes of the partition (its data stream).
    pub bytes: u64,
    /// Byte offset on the disk.
    pub offset: Option<u64>,
    /// Descriptor.
    pub desc: PartDesc,
    /// File system, from the partition type and boot sector, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<String>,
    #[serde(skip)]
    data: Option<StreamRef>,
}

/// A disk of a backup version.
#[derive(Debug, Clone, Serialize)]
pub struct Disk {
    /// Name inside the archive (`disk1`).
    pub name: String,
    /// N of `diskN`.
    pub index: u32,
    /// Bytes of the disk.
    pub bytes: u64,
    /// Bytes of the disk start stored (partition table area).
    pub head_bytes: u64,
    /// Descriptor.
    pub desc: DiskDesc,
    /// Partitions backed up.
    pub partitions: Vec<Partition>,
    #[serde(skip)]
    data: Option<StreamRef>,
}

/// A backup version.
#[derive(Debug, Clone, Serialize)]
pub struct Version {
    /// The version record.
    #[serde(flatten)]
    pub rec: VersionRec,
    /// True Image shows it (not an internal base copy).
    pub visible: bool,
    /// Its disks (empty while the archive is locked).
    pub disks: Vec<Disk>,
}

/// What an archive holds.
#[derive(Debug, Clone, Serialize)]
pub struct Info {
    /// The file opened.
    pub path: String,
    /// Every file of the archive.
    pub files: Vec<FileInfo>,
    /// Header format version.
    pub format_version: u64,
    /// Header copy used (global page) and its sequence number.
    pub header_page: u64,
    /// Sequence number.
    pub header_sequence: u64,
    /// Archive kind string (`disk`).
    pub archive_type: Option<String>,
    /// Archive GUID.
    pub archive_id: Option<String>,
    /// Computer name.
    pub computer: Option<String>,
    /// Product (`ATI 30.2.1.42980 Win`).
    pub product: Option<String>,
    /// Encryption algorithm (`none`, `AES-256-CBC`, ...).
    pub encryption: String,
    /// Encrypted and no password given: disks and partitions are not listed.
    pub locked: bool,
    /// Versions, oldest first.
    pub versions: Vec<Version>,
    /// Observations and damage found while opening.
    pub notes: Vec<String>,
}

/// Which disk or partition to view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Target {
    /// The default: the whole first disk when its partition table was
    /// stored, else its first partition.
    #[default]
    Auto,
    /// Disk N (1-based) as a whole.
    Disk(u32),
    /// Partition P (`partP`) of disk D.
    Partition(u32, u32),
}

/// An opened archive.
pub struct Archive {
    store: Arc<Store>,
    crypt: Option<Arc<Crypt>>,
    dir: Vec<Vec<u8>>,
    info: Info,
    segs: OnceLock<Arc<HashMap<u64, SegInfo>>>,
    /// Chunk map: what its walk lost, and cells the fallback scan found.
    seg_damage: OnceLock<(Vec<tree::Lost>, usize)>,
    extents: OnceLock<Extents>,
}

/// The data map as read.
struct Extents {
    /// Every extent the tree walk found.
    ex: Vec<Extent>,
    /// Key ranges the walk could not read.
    lost: Vec<tree::Lost>,
    /// Extents in those ranges found by scanning the archive for leaves.
    scanned: Vec<Extent>,
    /// The scan read every leaf, and the walk lost nothing to a missing or
    /// truncated file: no newer extent can hide behind the found ones.
    complete: bool,
}

impl std::fmt::Debug for Archive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Archive({})", self.info.path)
    }
}

/// Parse a header starting at global page `g`: the body bytes and slots.
fn read_header(store: &Store, g: u64) -> Result<(Vec<u8>, Vec<Vec<u8>>), String> {
    let first = store.page(g).map_err(|e| format!("header page {g}: {e}"))?;
    let size = be(&first, 8 + 4, 4).unwrap_or(0) as usize;
    if !(0x400..=MAX_HEADER).contains(&size) {
        return Err(format!("header of {size} bytes is implausible"));
    }
    let mut h = first[8..].to_vec();
    let mut k = 1;
    while h.len() < size {
        let p = store
            .page(g + k)
            .map_err(|e| format!("header page {}: {e}", g + k))?;
        if p[1] != store::T_HEADER {
            return Err(format!(
                "header continues on page {} of another type",
                g + k
            ));
        }
        h.extend_from_slice(&p[8..]);
        k += 1;
    }
    h.truncate(size);
    let mut slots = Vec::new();
    let mut o = 0x400usize;
    for _ in 0..19 {
        let Some(l) = be(&h, o, 4) else { break };
        let l = l as usize;
        let v = h
            .get(o + 4..o + 4 + l)
            .ok_or_else(|| format!("header slot of {l} bytes runs past the header"))?;
        slots.push(v.to_vec());
        o += 4 + ((l + 3) & !3);
    }
    if slots.len() < 10 {
        return Err("header directory too short".into());
    }
    Ok((h, slots))
}

fn sb(dir: &[Vec<u8>], slot: usize) -> Result<Superblock, String> {
    Superblock::parse(dir.get(slot).ok_or("missing header slot")?)
        .map_err(|e| format!("slot {slot}: {e}"))
}

fn lost_note(what: &str, c: &[Cells]) -> Vec<String> {
    c.iter()
        .flat_map(|x| x.lost.iter())
        .map(|l| format!("{what}: part of the tree is unreadable ({})", l.why))
        .collect()
}

impl Archive {
    /// Open the archive `path` belongs to.
    pub fn open(path: &Path, opts: &OpenOptions) -> Result<Archive, Error> {
        let store = Store::open(path, &opts.extra)?;
        let cands = store.header_candidates();
        if cands.is_empty() {
            let miss = store.parts.iter().any(|p| !p.present);
            return Err(Error::new(
                if miss {
                    ErrorKind::MissingPart
                } else {
                    ErrorKind::Damaged
                },
                format!(
                    "{}: no readable archive header in any file of the backup{}",
                    path.display(),
                    if miss {
                        " (a file of it is missing: the header is in the last one)"
                    } else {
                        ""
                    }
                ),
            ));
        }
        let store = Arc::new(store);
        let mut skipped = Vec::new();
        for (i, &(g, seq)) in cands.iter().enumerate() {
            let (h, dir) = match read_header(&store, g) {
                Ok(x) => x,
                Err(e) => {
                    skipped.push(format!("header copy at page {g} (sequence {seq}): {e}"));
                    continue;
                }
            };
            match Archive::from_header(path, store.clone(), g, seq, &h, dir, opts) {
                Ok(mut a) => {
                    if i > 0 {
                        a.info.notes.insert(
                            0,
                            format!(
                                "the newest header copy was unusable; using the copy at page {g} \
                                 (sequence {seq})"
                            ),
                        );
                    }
                    a.info.notes.extend(skipped);
                    return Ok(a);
                }
                Err(e) if matches!(e.kind, ErrorKind::WrongPassword | ErrorKind::Unsupported) => {
                    return Err(e)
                }
                Err(e) => skipped.push(format!("header copy at page {g} (sequence {seq}): {e}")),
            }
        }
        Err(Error::damaged(format!(
            "{}: no archive header copy could be used: {}",
            path.display(),
            skipped.join("; ")
        )))
    }

    fn from_header(
        path: &Path,
        store: Arc<Store>,
        g: u64,
        seq: u64,
        h: &[u8],
        dir: Vec<Vec<u8>>,
        opts: &OpenOptions,
    ) -> Result<Archive, Error> {
        let mut notes = store.notes.clone();
        let strings: Vec<String> = dir
            .get(9)
            .map(|s| {
                s.split(|&b| b == 0)
                    .map(|x| String::from_utf8_lossy(x).into_owned())
                    .collect()
            })
            .unwrap_or_default();
        let pick = |i: usize| strings.get(i).filter(|s| !s.is_empty()).cloned();
        let alg = h[0x0B];
        // Versions (never encrypted in our samples).
        let vsb = sb(&dir, 5).map_err(Error::damaged)?;
        let vsrc = tree::read_all(&store, &vsb, None);
        notes.extend(lost_note("versions", &vsrc));
        let mut versions: Vec<VersionRec> = tree::merge(&vsrc)
            .iter()
            .filter_map(|(k, v)| VersionRec::parse(k, v))
            .collect();
        versions.sort_by_key(|v| v.id);
        if versions.is_empty() && vsrc.iter().all(|c| c.lost.is_empty()) {
            notes.push("the archive holds no finished backup version".into());
        }
        if versions.is_empty() && vsrc.iter().any(|c| !c.lost.is_empty()) {
            return Err(Error::damaged("the version list is unreadable"));
        }
        let mut a = Archive {
            store: store.clone(),
            crypt: None,
            dir,
            info: Info {
                path: path.display().to_string(),
                files: store
                    .parts
                    .iter()
                    .map(|p| FileInfo {
                        number: p.number,
                        path: p.path.display().to_string(),
                        present: p.present,
                        bytes: p.bytes,
                        first_page: p.first_page,
                        placement_assumed: p.placement_assumed,
                    })
                    .collect(),
                format_version: be(h, 8, 2).unwrap_or(0),
                header_page: g,
                header_sequence: seq,
                archive_type: pick(0),
                archive_id: pick(3),
                computer: pick(4),
                product: pick(5),
                encryption: crypt::alg_name(alg).to_string(),
                locked: false,
                versions: Vec::new(),
                notes: Vec::new(),
            },
            segs: OnceLock::new(),
            seg_damage: OnceLock::new(),
            extents: OnceLock::new(),
        };
        if alg != 0 {
            match opts.key {
                None => {
                    a.info.locked = true;
                    notes.push(format!(
                        "encrypted ({}): give the password to list disks and read data",
                        crypt::alg_name(alg)
                    ));
                }
                Some(k) => a.unlock(k, alg)?,
            }
        }
        // Names.
        let names = if a.info.locked {
            Vec::new()
        } else {
            let nsb = sb(&a.dir, 0).map_err(Error::damaged)?;
            let nsrc = tree::read_all(&store, &nsb, a.crypt.as_deref());
            notes.extend(lost_note("names", &nsrc));
            if nsrc.iter().all(|c| c.cells.is_empty()) && nsrc.iter().any(|c| !c.lost.is_empty()) {
                return Err(Error::damaged("the name tree is unreadable"));
            }
            tree::merge(&nsrc)
                .iter()
                .filter_map(|(k, v)| NameRec::parse(k, v))
                .collect::<Vec<_>>()
        };
        let mut out = Vec::new();
        for v in versions {
            let disks = a.disks_of(v.id, &names, &mut notes);
            out.push(Version {
                visible: v.kind != VersionKind::BaseCopy,
                rec: v,
                disks,
            });
        }
        a.info.versions = out;
        a.info.notes = notes;
        Ok(a)
    }

    /// Unwrap the data key with the user's password and confirm it.
    fn unlock(&mut self, key: &Key, alg: u8) -> Result<(), Error> {
        let ksb = sb(&self.dir, 7).map_err(Error::damaged)?;
        let cells = tree::merge(&tree::read_all(&self.store, &ksb, None));
        let recs: Vec<PasswordRecord> = cells
            .iter()
            .filter_map(|(k, v)| PasswordRecord::parse(k, v))
            .filter_map(Result::ok)
            .collect();
        if recs.is_empty() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "encrypted, but the archive has no password key record (certificate-protected \
                 archives are not supported)",
            ));
        }
        if crypt::key_len(alg).is_none() || alg >= 5 {
            return Err(Error::new(
                ErrorKind::Unsupported,
                format!(
                    "{} archives are not supported yet (no sample to check against)",
                    crypt::alg_name(alg)
                ),
            ));
        }
        for r in &recs {
            let c = r
                .unwrap(key)
                .map_err(|e| Error::new(ErrorKind::Damaged, e))?;
            let Some(c) = c else { continue };
            let c = Arc::new(c);
            if self.confirm_key(&c) {
                self.crypt = Some(c);
                return Ok(());
            }
        }
        Err(Error::new(
            ErrorKind::WrongPassword,
            "wrong password: it does not open this backup",
        ))
    }

    /// Whether `c` decodes the archive's encrypted name tree, or failing
    /// that its first encrypted chunks with a matching SHA-1.
    fn confirm_key(&self, c: &Crypt) -> bool {
        if let Ok(nsb) = sb(&self.dir, 0) {
            if nsb.mem_encrypted() {
                return tree::decode_area(&nsb.mem, nsb.mem_enc, nsb.mem_decoded, Some(c))
                    .and_then(|d| tree::leaf_cells(&d, nsb.mem_count, nsb.klen, nsb.vlen))
                    .is_ok();
            }
        }
        let Ok(segs) = self.segments() else {
            return false;
        };
        let mut ids: Vec<&u64> = segs.keys().collect();
        ids.sort();
        for id in ids.into_iter().take(8) {
            let info = segs[id];
            match view::decode_segment(&self.store, Some(c), &info, true) {
                Ok(_) => return true,
                Err(e) if e.contains("page") => continue,
                Err(_) => return false,
            }
        }
        false
    }

    /// What the archive holds.
    pub fn info(&self) -> &Info {
        &self.info
    }

    fn disks_of(&self, ver: u32, names: &[NameRec], notes: &mut Vec<String>) -> Vec<Disk> {
        let mine: Vec<&NameRec> = names.iter().filter(|n| n.version == ver).collect();
        let mut disks: BTreeMap<u32, Disk> = BTreeMap::new();
        for n in &mine {
            let Some(rest) = n.name.strip_prefix("disk") else {
                continue;
            };
            if n.kind == 257 {
                continue;
            }
            let (d, part) = match rest.split_once("/part") {
                Some((d, p)) => (d.parse::<u32>().ok(), p.parse::<u32>().ok()),
                None => (rest.parse::<u32>().ok(), None),
            };
            let Some(d) = d else { continue };
            let disk = disks.entry(d).or_insert_with(|| Disk {
                name: format!("disk{d}"),
                index: d,
                bytes: 0,
                head_bytes: 0,
                desc: DiskDesc::default(),
                partitions: Vec::new(),
                data: None,
            });
            let desc = n.stream(1).and_then(|s| self.small_stream(ver, s).ok());
            match part {
                None => {
                    disk.data = n.stream(0);
                    disk.head_bytes = n.stream(0).map(|s| s.bytes).unwrap_or(0);
                    if let Some(b) = desc {
                        disk.desc = DiskDesc::parse(&b);
                    }
                }
                Some(p) => {
                    let desc = desc.map(|b| PartDesc::parse(&b)).unwrap_or_default();
                    let ss = desc.sector_size.unwrap_or(512);
                    let data = n.stream(0);
                    disk.partitions.push(Partition {
                        name: n.name.clone(),
                        index: p,
                        bytes: data.map(|s| s.bytes).unwrap_or(0),
                        offset: desc.first_sector.map(|s| s.saturating_mul(ss)),
                        filesystem: fs_name(desc.type_byte),
                        desc,
                        data,
                    });
                }
            }
        }
        let mut out: Vec<Disk> = disks.into_values().collect();
        for d in &mut out {
            d.partitions.sort_by_key(|p| p.index);
            let ends = d
                .partitions
                .iter()
                .filter_map(|p| p.offset.map(|o| o + p.bytes))
                .max()
                .unwrap_or(0);
            d.bytes = d
                .desc
                .sectors
                .map(|s| s.saturating_mul(512))
                .unwrap_or(0)
                .max(ends)
                .max(d.head_bytes);
            if d.data.is_none() {
                notes.push(format!(
                    "version {ver}: {} has no stored disk start",
                    d.name
                ));
            }
        }
        out
    }

    /// A small stream (a descriptor) read whole.
    fn small_stream(&self, ver: u32, s: StreamRef) -> Result<Vec<u8>, String> {
        if s.bytes > 1 << 20 {
            return Err("descriptor too large".into());
        }
        let mut v = self
            .stream_view(ver, s, "descriptor".into())
            .map_err(|e| e.msg)?;
        let mut buf = vec![0u8; s.bytes as usize];
        use std::io::Read;
        v.read_exact(&mut buf).map_err(|e| e.to_string())?;
        Ok(buf)
    }

    /// The chunk map.
    fn segments(&self) -> Result<Arc<HashMap<u64, SegInfo>>, Error> {
        if let Some(s) = self.segs.get() {
            return Ok(s.clone());
        }
        let ssb = sb(&self.dir, 2).map_err(Error::damaged)?;
        let src = tree::read_all(&self.store, &ssb, self.crypt.as_deref());
        let lost: Vec<tree::Lost> = src.iter().flat_map(|c| c.lost.iter().cloned()).collect();
        let mut cells = tree::merge(&src);
        let mut scanned = 0;
        if !lost.is_empty() && ssb.klen == 8 && ssb.vlen == 32 {
            // A chunk found this way is still checked against its SHA-1
            // whenever it is read.
            let known = src
                .iter()
                .flat_map(|c| c.cells.iter().map(|x| x.0.clone()))
                .collect();
            let (more, _) =
                tree::scan_leaves(&self.store, 8, 32, self.crypt.as_deref(), &lost, &known);
            scanned = more.len();
            cells.extend(more);
        }
        let _ = self.seg_damage.set((lost, scanned));
        let mut m = HashMap::new();
        for (k, v) in cells {
            let (Some(id), Some(pages), Some(first)) =
                (be(&k, 0, 8), crate::util::le(&v, 0, 4), be(&v, 4, 4))
            else {
                continue;
            };
            let mut sha1 = [0u8; 20];
            if let Some(h) = v.get(12..32) {
                sha1.copy_from_slice(h);
            }
            m.insert(
                id,
                SegInfo {
                    pages: pages as u32,
                    first,
                    sha1,
                },
            );
        }
        let m = Arc::new(m);
        let _ = self.segs.set(m.clone());
        Ok(m)
    }

    /// The data map: every extent, and the stream ranges lost to damage.
    fn extents(&self) -> Result<&Extents, Error> {
        if let Some(e) = self.extents.get() {
            return Ok(e);
        }
        let dsb = sb(&self.dir, 1).map_err(Error::damaged)?;
        if dsb.klen != 31 || dsb.vlen != 10 {
            return Err(Error::new(
                ErrorKind::Unsupported,
                format!(
                    "data map with {}-byte keys and {}-byte values",
                    dsb.klen, dsb.vlen
                ),
            ));
        }
        let src = tree::read_all(&self.store, &dsb, self.crypt.as_deref());
        let lost: Vec<tree::Lost> = src.iter().flat_map(|c| c.lost.iter().cloned()).collect();
        let ex: Vec<Extent> = tree::merge(&src)
            .iter()
            .filter_map(|(k, v)| Extent::parse(k, v))
            .collect();
        let mut scanned = Vec::new();
        let mut complete = false;
        if !lost.is_empty() {
            let known = src
                .iter()
                .flat_map(|c| c.cells.iter().map(|x| x.0.clone()))
                .collect();
            let (cells, all) =
                tree::scan_leaves(&self.store, 31, 10, self.crypt.as_deref(), &lost, &known);
            scanned = cells
                .iter()
                .filter_map(|(k, v)| Extent::parse(k, v))
                .collect();
            let gone = [
                PageError::Missing.to_string(),
                PageError::Truncated.to_string(),
            ];
            complete = all
                && !lost
                    .iter()
                    .any(|l| gone.iter().any(|g| l.why.contains(g.as_str())));
        }
        let _ = self.extents.set(Extents {
            ex,
            lost,
            scanned,
            complete,
        });
        Ok(self.extents.get().expect("just set"))
    }

    /// A view of one stream (for version `ver`).
    fn stream_view(&self, ver: u32, s: StreamRef, label: String) -> Result<View, Error> {
        let layer = self.layer(ver, s, 0)?;
        Ok(View::build(
            self.store.clone(),
            self.crypt.clone(),
            self.segments()?,
            &[layer],
            s.bytes,
            label,
        ))
    }

    fn layer(&self, ver: u32, s: StreamRef, at: u64) -> Result<Layer, Error> {
        let Extents {
            ex,
            lost,
            scanned,
            complete,
        } = self.extents()?;
        let mut extents: Vec<Extent> = ex
            .iter()
            .filter(|e| e.stream == s.stream && e.version <= ver)
            .copied()
            .collect();
        let key = |k: &Option<Vec<u8>>| {
            k.as_ref()
                .and_then(|k| Some((be(k, 0, 8)?, be(k, 8, 8)?, be(k, 16, 3)?)))
        };
        let mut lr = Vec::new();
        for l in lost {
            let a = key(&l.after);
            let b = key(&l.upto);
            let lo = match a {
                None => 0,
                Some((st, _, _)) if st < s.stream => 0,
                Some((st, off, len)) if st == s.stream => off + len,
                _ => continue,
            };
            let hi = match b {
                None => s.bytes,
                Some((st, _, _)) if st > s.stream => s.bytes,
                Some((st, off, len)) if st == s.stream => off + len,
                _ => continue,
            };
            if hi > lo {
                lr.push((lo, hi));
            }
        }
        // Extents the fallback scan found: when it saw every leaf, all of
        // them up to this version (newest wins as usual); else only this
        // very version's, which nothing newer can hide. An older one could
        // be covered by a lost newer extent, so its bytes stay unreadable.
        let found: Vec<Extent> = scanned
            .iter()
            .filter(|e| {
                e.stream == s.stream && (e.version == ver || (*complete && e.version <= ver))
            })
            .copied()
            .collect();
        if !found.is_empty() {
            lr = subtract(
                &lr,
                found.iter().map(|e| (e.off, e.off.saturating_add(e.len))),
            );
            extents.extend(found);
        }
        Ok(Layer {
            at,
            len: s.bytes,
            extents,
            lost: lr,
        })
    }

    /// The version: `None` for the newest visible one.
    pub fn version(&self, id: Option<u32>) -> Result<&Version, Error> {
        match id {
            Some(i) => self
                .info
                .versions
                .iter()
                .find(|v| v.rec.id == i)
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Usage,
                        format!(
                            "no backup version {i} (versions: {})",
                            self.info
                                .versions
                                .iter()
                                .map(|v| v.rec.id.to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    )
                }),
            None => self
                .info
                .versions
                .iter()
                .rev()
                .find(|v| v.visible)
                .or(self.info.versions.last())
                .ok_or_else(|| Error::damaged("the archive holds no backup version")),
        }
    }

    /// A byte view of a disk or partition of a version (`None`: newest).
    /// Damage the maps show is already in [`View::bad`]; run
    /// [`View::check`] to find damaged chunks too.
    pub fn view(&self, version: Option<u32>, target: Target) -> Result<View, Error> {
        if self.info.locked {
            return Err(Error::new(
                ErrorKind::NeedPassword,
                "the backup is encrypted: give its password (--password-stdin, --key-file or \
                 the prompt)",
            ));
        }
        let v = self.version(version)?;
        let ver = v.rec.id;
        let disk_of = |d: u32| {
            v.disks.iter().find(|x| x.index == d).ok_or_else(|| {
                Error::new(ErrorKind::Usage, format!("version {ver} has no disk {d}"))
            })
        };
        let target = match target {
            Target::Auto => {
                let d = v.disks.first().ok_or_else(|| {
                    Error::new(ErrorKind::Damaged, format!("version {ver} lists no disk"))
                })?;
                if self.table_stored(ver, d) || d.partitions.is_empty() {
                    Target::Disk(d.index)
                } else {
                    Target::Partition(d.index, d.partitions[0].index)
                }
            }
            t => t,
        };
        match target {
            Target::Disk(di) => {
                let d = disk_of(di)?;
                let mut layers = Vec::new();
                if let Some(s) = d.data {
                    layers.push(self.layer(ver, s, 0)?);
                }
                let mut notes = Vec::new();
                for p in &d.partitions {
                    match (p.data, p.offset) {
                        (Some(s), Some(o)) => layers.push(self.layer(ver, s, o)?),
                        _ => notes.push(format!(
                            "{}: no position on the disk recorded; read it with --backup-part {}",
                            p.name, p.index
                        )),
                    }
                }
                let mut view = View::build(
                    self.store.clone(),
                    self.crypt.clone(),
                    self.segments()?,
                    &layers,
                    d.bytes,
                    format!("version {ver}, {}", d.name),
                );
                if !self.table_stored(ver, d) {
                    notes.push(format!(
                        "the backup holds partitions of {} but not its partition table: \
                         read a partition with --backup-part N",
                        d.name
                    ));
                }
                if d.head_bytes >= 34 * 512 {
                    notes.push(
                        "the backup GPT copy at the end of the disk is not stored (True Image \
                         writes it on restore); it reads as zeros"
                            .into(),
                    );
                }
                view.notes.extend(notes);
                Ok(view)
            }
            Target::Partition(di, pi) => {
                let d = disk_of(di)?;
                let p = d.partitions.iter().find(|p| p.index == pi).ok_or_else(|| {
                    Error::new(
                        ErrorKind::Usage,
                        format!(
                            "version {ver}, {}: no partition {pi} (backed up: {})",
                            d.name,
                            d.partitions
                                .iter()
                                .map(|p| p.index.to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    )
                })?;
                let s = p.data.ok_or_else(|| {
                    Error::damaged(format!("{}: no data stream recorded", p.name))
                })?;
                self.stream_view(ver, s, format!("version {ver}, {}", p.name))
            }
            Target::Auto => unreachable!("resolved above"),
        }
    }

    /// Whether the disk start stored holds a complete partition table.
    fn table_stored(&self, ver: u32, d: &Disk) -> bool {
        let Some(s) = d.data else { return false };
        let want = s.bytes.min(34 * 512);
        if want < 512 {
            return false;
        }
        let Ok(mut v) = self.stream_view(ver, StreamRef { bytes: want, ..s }, String::new()) else {
            return false;
        };
        let mut buf = vec![0u8; want as usize];
        use std::io::Read;
        if v.read_exact(&mut buf).is_err() || buf[510..512] != [0x55, 0xAA] {
            return false;
        }
        let protective = (0..4).any(|i| buf[446 + 16 * i + 4] == 0xEE);
        if !protective {
            return true;
        }
        // GPT: the header and all 128 entries (LBA 1..33) must be stored.
        buf.len() >= 34 * 512 && &buf[512..520] == b"EFI PART"
    }

    /// Check every page checksum of the archive and decode every chunk,
    /// comparing SHA-1s. `progress(done, total)` returning false stops.
    pub fn verify(
        &self,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<VerifyReport, Error> {
        let segs = self.segments()?;
        let mut rep = VerifyReport {
            pages: self.store.end_page(),
            ..Default::default()
        };
        // Pages: every page of every present file.
        let mut bad_pages = Vec::new();
        let mut buf = vec![0u8; PAGE];
        let total = rep.pages + segs.len() as u64;
        let mut done = 0u64;
        for p in self.store.parts.iter().filter(|p| p.present) {
            for k in 0..p.pages {
                if done % 256 == 0 && !progress(done, total) {
                    rep.cancelled = true;
                    return Ok(rep);
                }
                done += 1;
                if let Err(e) = self.store.page_into(p.first_page + k, &mut buf) {
                    bad_pages.push((p.first_page + k, e.to_string()));
                }
            }
        }
        rep.bad_pages = bad_pages.len() as u64;
        rep.page_errors = bad_pages.into_iter().take(100).collect();
        let mut ids: Vec<(&u64, &SegInfo)> = segs.iter().collect();
        ids.sort_by_key(|x| x.1.first);
        for (id, info) in ids {
            if done % 16 == 0 && !progress(done, total) {
                rep.cancelled = true;
                return Ok(rep);
            }
            done += 1;
            rep.chunks += 1;
            if let Err(e) = view::decode_segment(&self.store, self.crypt.as_deref(), info, true) {
                rep.bad_chunks += 1;
                if rep.chunk_errors.len() < 100 {
                    rep.chunk_errors.push((*id, e));
                }
            }
        }
        if let Ok(Extents {
            ex, lost, scanned, ..
        }) = self.extents()
        {
            rep.extents = ex.len() as u64;
            rep.map_recovered += scanned.len() as u64;
            rep.missing_chunk_refs = ex
                .iter()
                .filter(|e| e.seg != 0 && !segs.contains_key(&e.seg))
                .count() as u64;
            rep.map_damage = lost
                .iter()
                .map(|l| format!("data map: {}", l.why))
                .collect();
        }
        if let Some((lost, n)) = self.seg_damage.get() {
            rep.map_damage
                .extend(lost.iter().map(|l| format!("chunk map: {}", l.why)));
            rep.map_recovered += *n as u64;
        }
        rep.missing_files = self
            .store
            .parts
            .iter()
            .filter(|p| !p.present)
            .map(|p| p.path.display().to_string())
            .collect();
        progress(total, total);
        rep.ok = rep.bad_pages == 0
            && rep.bad_chunks == 0
            && rep.missing_chunk_refs == 0
            && rep.map_damage.is_empty()
            && rep.missing_files.is_empty();
        Ok(rep)
    }
}

/// The result of [`Archive::verify`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct VerifyReport {
    /// Pages in all files.
    pub pages: u64,
    /// Pages failing their checksum (or unreadable).
    pub bad_pages: u64,
    /// The first of them, with why.
    pub page_errors: Vec<(u64, String)>,
    /// Chunks decoded.
    pub chunks: u64,
    /// Chunks that failed (missing pages, decode, SHA-1).
    pub bad_chunks: u64,
    /// The first of them, with why.
    pub chunk_errors: Vec<(u64, String)>,
    /// Data-map extents.
    pub extents: u64,
    /// Extents naming chunks the chunk map lacks.
    pub missing_chunk_refs: u64,
    /// Unreadable parts of the data and chunk maps.
    pub map_damage: Vec<String>,
    /// Map cells in those parts found again by scanning the archive for
    /// tree leaves (used only where they can be trusted).
    pub map_recovered: u64,
    /// Files of the archive that are missing.
    pub missing_files: Vec<String>,
    /// Everything checked out.
    pub ok: bool,
    /// Stopped early.
    pub cancelled: bool,
}

/// `ranges` minus the union of `cut` (all half-open).
fn subtract(ranges: &[(u64, u64)], cut: impl Iterator<Item = (u64, u64)>) -> Vec<(u64, u64)> {
    let mut cut: Vec<(u64, u64)> = cut.filter(|c| c.1 > c.0).collect();
    cut.sort_unstable();
    let mut out = Vec::new();
    for &(lo, hi) in ranges {
        let mut p = lo;
        for &(a, b) in &cut {
            if b <= p || a >= hi {
                continue;
            }
            if a > p {
                out.push((p, a));
            }
            p = p.max(b);
            if p >= hi {
                break;
            }
        }
        if p < hi {
            out.push((p, hi));
        }
    }
    out
}

/// A file-system name from an MBR-style partition type byte.
fn fs_name(t: Option<u8>) -> Option<String> {
    Some(
        match t? {
            0x07 => "NTFS or exFAT",
            0x0B | 0x0C => "FAT32",
            0x01 | 0x04 | 0x06 | 0x0E => "FAT",
            0x83 => "Linux",
            0xAF => "HFS+/APFS",
            _ => return None,
        }
        .to_string(),
    )
}
