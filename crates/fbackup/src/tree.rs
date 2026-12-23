// SPDX-License-Identifier: GPL-3.0-or-later
//! Folder listings (tree blobs): one [`Node`] per file, folder, link or
//! special file, with its metadata and its content (chunk ids) or subtree.
//! A tree is stored as a JSON blob, so an unchanged folder has the same id
//! in every snapshot and is stored once. See docs/FBACKUP-FORMAT.md,
//! "Trees".
//!
//! Provenance: original code; our own format. File metadata as returned by
//! lstat(2) (POSIX `struct stat`).

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::format::{hex, unhex};
use crate::{Error, Id, Result};

/// What a node is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeKind {
    #[default]
    File,
    Dir,
    Symlink,
    Fifo,
    Socket,
    Chardev,
    Blockdev,
}

impl NodeKind {
    pub fn name(self) -> &'static str {
        match self {
            NodeKind::File => "file",
            NodeKind::Dir => "dir",
            NodeKind::Symlink => "symlink",
            NodeKind::Fifo => "fifo",
            NodeKind::Socket => "socket",
            NodeKind::Chardev => "chardev",
            NodeKind::Blockdev => "blockdev",
        }
    }

    /// The kind of a file type from lstat.
    pub fn of(ft: &std::fs::FileType) -> NodeKind {
        use std::os::unix::fs::FileTypeExt;
        if ft.is_dir() {
            NodeKind::Dir
        } else if ft.is_symlink() {
            NodeKind::Symlink
        } else if ft.is_fifo() {
            NodeKind::Fifo
        } else if ft.is_socket() {
            NodeKind::Socket
        } else if ft.is_char_device() {
            NodeKind::Chardev
        } else if ft.is_block_device() {
            NodeKind::Blockdev
        } else {
            NodeKind::File
        }
    }
}

/// One chunk of a file: its id and length. Written as `"<hex id>:<len>"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChunkRef {
    pub id: Id,
    pub len: u32,
}

impl Serialize for ChunkRef {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{}:{}", self.id.hex(), self.len))
    }
}

impl<'de> Deserialize<'de> for ChunkRef {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<ChunkRef, D::Error> {
        let s = String::deserialize(d)?;
        let bad = || serde::de::Error::custom("a chunk is '<64 hex digits>:<length>'");
        let (id, len) = s.split_once(':').ok_or_else(bad)?;
        Ok(ChunkRef {
            id: Id::parse(id).ok_or_else(bad)?,
            len: len.parse().map_err(|_| bad())?,
        })
    }
}

/// An extended attribute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Xattr {
    /// The name (`user.comment`); names that are not UTF-8 are in `name_hex`.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_hex: Option<String>,
    /// The value in hex.
    pub value: String,
}

impl Xattr {
    pub fn new(name: &OsStr, value: &[u8]) -> Xattr {
        let (name, name_hex) = text_or_hex(name.as_bytes());
        Xattr {
            name,
            name_hex,
            value: hex(value),
        }
    }

    pub fn name_os(&self) -> OsString {
        OsString::from_vec(bytes_of(&self.name, self.name_hex.as_deref()))
    }

    pub fn value_bytes(&self) -> Vec<u8> {
        unhex(&self.value).unwrap_or_default()
    }
}

/// Text as it is when it is UTF-8; otherwise a lossy text for people plus
/// the exact bytes in hex.
fn text_or_hex(b: &[u8]) -> (String, Option<String>) {
    match std::str::from_utf8(b) {
        Ok(s) => (s.to_owned(), None),
        Err(_) => (String::from_utf8_lossy(b).into_owned(), Some(hex(b))),
    }
}

fn bytes_of(text: &str, hexed: Option<&str>) -> Vec<u8> {
    match hexed.and_then(unhex) {
        Some(b) => b,
        None => text.as_bytes().to_vec(),
    }
}

/// One entry of a folder.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Node {
    /// The name; names that are not UTF-8 are exact in `name_hex`.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_hex: Option<String>,
    pub kind: NodeKind,
    /// `st_mode` (type and permission bits).
    #[serde(default)]
    pub mode: u32,
    #[serde(default)]
    pub uid: u32,
    #[serde(default)]
    pub gid: u32,
    /// Bytes of content stored (files).
    #[serde(default)]
    pub size: u64,
    /// Times in nanoseconds since the Unix epoch. The access time is not
    /// recorded (0): it changes on every read and would make every folder
    /// listing new in each snapshot; restores set it to `mtime`.
    #[serde(default)]
    pub mtime: i64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub atime: i64,
    #[serde(default)]
    pub ctime: i64,
    /// Inode and device at backup time (to spot unchanged files next time).
    #[serde(default)]
    pub inode: u64,
    #[serde(default)]
    pub dev: u64,
    #[serde(default)]
    pub nlink: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rdev: Option<u64>,
    /// Hard link group of a file that had more than one name at backup
    /// time (`nlink` > 1): `[dev, inode]`. Files of one source with the
    /// same group were one file, and a restore links them again. Absent in
    /// snapshots made before hard links were recorded (restored as
    /// separate files), and on anything but files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<[u64; 2]>,
    /// File content, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ChunkRef>,
    /// Folder content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtree: Option<Id>,
    /// Symlink target; exact bytes in `target_hex` when not UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub xattrs: Vec<Xattr>,
    /// Byte ranges `[offset, length]` of the source that could not be read
    /// (stored as zeros).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreadable: Vec<[u64; 2]>,
    /// Why something about this entry could not be backed up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Node {
    pub fn set_name(&mut self, name: &OsStr) {
        let (t, h) = text_or_hex(name.as_bytes());
        self.name = t;
        self.name_hex = h;
    }

    /// The exact name.
    pub fn name_bytes(&self) -> Vec<u8> {
        bytes_of(&self.name, self.name_hex.as_deref())
    }

    pub fn name_os(&self) -> OsString {
        OsString::from_vec(self.name_bytes())
    }

    pub fn set_target(&mut self, t: &OsStr) {
        let (s, h) = text_or_hex(t.as_bytes());
        self.target = Some(s);
        self.target_hex = h;
    }

    pub fn target_os(&self) -> Option<OsString> {
        let t = self.target.as_deref()?;
        Some(OsString::from_vec(bytes_of(t, self.target_hex.as_deref())))
    }

    /// Permission bits.
    pub fn perm(&self) -> u32 {
        self.mode & 0o7777
    }

    /// Bytes not read from the source.
    pub fn unreadable_bytes(&self) -> u64 {
        self.unreadable.iter().map(|r| r[1]).sum()
    }

    /// The hard link group of a file (`None` for anything else).
    pub fn link_group(&self) -> Option<[u64; 2]> {
        self.link.filter(|_| self.kind == NodeKind::File)
    }
}

/// A hard link group as shown to people: `dev:inode`.
pub fn link_name(g: [u64; 2]) -> String {
    format!("{}:{}", g[0], g[1])
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// Whether a name is safe to create inside a folder: not empty, no `/` or
/// NUL, not `.` or `..`.
pub fn safe_name(b: &[u8]) -> bool {
    !b.is_empty() && b != b"." && b != b".." && !b.contains(&b'/') && !b.contains(&0)
}

/// A folder listing, sorted by name bytes.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Tree {
    pub nodes: Vec<Node>,
}

impl Tree {
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// Parses and checks a tree blob: every name safe and unique, content
    /// sizes consistent.
    pub fn decode(b: &[u8]) -> Result<Tree> {
        let t: Tree = serde_json::from_slice(b)
            .map_err(|e| Error::Corrupt(format!("folder listing: {e}")))?;
        let mut prev: Option<Vec<u8>> = None;
        for n in &t.nodes {
            let name = n.name_bytes();
            if !safe_name(&name) {
                return Err(Error::Corrupt(format!(
                    "folder listing: unsafe name '{}'",
                    n.name
                )));
            }
            if prev.as_ref().is_some_and(|p| *p >= name) {
                return Err(Error::Corrupt(
                    "folder listing: names not sorted or repeated".into(),
                ));
            }
            let sum: u64 = n.content.iter().map(|c| u64::from(c.len)).sum();
            if n.kind == NodeKind::File && sum != n.size {
                return Err(Error::Corrupt(format!(
                    "folder listing: '{}' size {} but {} bytes of chunks",
                    n.name, n.size, sum
                )));
            }
            prev = Some(name);
        }
        Ok(t)
    }

    /// Sorts by name bytes (as [`Tree::decode`] requires).
    pub fn sort(&mut self) {
        self.nodes.sort_by_key(|n| n.name_bytes());
    }

    pub fn find(&self, name: &[u8]) -> Option<&Node> {
        self.nodes
            .binary_search_by(|n| n.name_bytes().as_slice().cmp(name))
            .ok()
            .map(|i| &self.nodes[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_names_and_checks() {
        let mut a = Node {
            kind: NodeKind::File,
            link: Some([2049, u64::MAX]),
            size: 5,
            content: vec![ChunkRef {
                id: Id::of(b"hello"),
                len: 5,
            }],
            xattrs: vec![Xattr::new(OsStr::new("user.x"), &[0, 255])],
            ..Node::default()
        };
        a.set_name(OsStr::from_bytes(b"caf\xe9"));
        let mut b = Node {
            kind: NodeKind::Symlink,
            ..Node::default()
        };
        b.set_name(OsStr::new("link"));
        b.set_target(OsStr::from_bytes(b"../\xff"));
        let mut t = Tree { nodes: vec![a, b] };
        t.sort();
        let d = Tree::decode(&t.encode()).unwrap();
        assert_eq!(d, t);
        assert_eq!(d.find(b"caf\xe9").unwrap().size, 5);
        assert_eq!(
            d.find(b"link").unwrap().target_os().unwrap().as_bytes(),
            b"../\xff"
        );
        assert_eq!(d.nodes[0].xattrs[0].value_bytes(), vec![0, 255]);
        assert_eq!(d.nodes[0].link_group(), Some([2049, u64::MAX]));
        assert_eq!(link_name([2049, 7]), "2049:7");
        // A listing without `link` (written before hard links were
        // recorded) still reads; a node without it is in no group, and
        // `link` on anything but a file is ignored.
        let old =
            Tree::decode(br#"{"nodes":[{"name":"a","kind":"file","nlink":2,"inode":5}]}"#).unwrap();
        assert_eq!(old.nodes[0].link_group(), None);
        let odd = Tree::decode(br#"{"nodes":[{"name":"d","kind":"dir","link":[1,2]}]}"#).unwrap();
        assert_eq!(odd.nodes[0].link_group(), None);
        // Without a group nothing new is written: old readers see the same
        // bytes as before.
        let plain = Tree {
            nodes: vec![Node {
                name: "x".into(),
                ..Node::default()
            }],
        };
        assert!(!String::from_utf8(plain.encode())
            .unwrap()
            .contains("\"link\""));
        for bad in [
            r#"{"nodes":[{"name":"..","kind":"dir"}]}"#,
            r#"{"nodes":[{"name":"a/b","kind":"dir"}]}"#,
            r#"{"nodes":[{"name":"b","kind":"dir"},{"name":"a","kind":"dir"}]}"#,
            r#"{"nodes":[{"name":"a","kind":"file","size":3}]}"#,
            r#"{"nodes":[{"name":"x","name_hex":"2e2e","kind":"dir"}]}"#,
            r#"{"nodes":[{"name":"a","kind":"file","content":["00:1"]}]}"#,
            r#"{"nodes":[{"name":"a","kind":"file","link":[1]}]}"#,
            r#"{"nodes":[{"name":"a","kind":"file","link":[1,-2]}]}"#,
            r#"{"nodes":[{"name":"a","kind":"file","link":"1:2"}]}"#,
            r#"[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[["#,
        ] {
            assert!(Tree::decode(bad.as_bytes()).is_err(), "{bad}");
        }
        let mut seed = 3u64;
        let good = t.encode();
        for _ in 0..2000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(7);
            let mut x = good.clone();
            let i = (seed >> 33) as usize % x.len();
            x[i] = (seed >> 13) as u8;
            let _ = Tree::decode(&x);
            let _ = Tree::decode(&x[..i]);
        }
    }
}
