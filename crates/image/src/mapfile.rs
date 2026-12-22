// SPDX-License-Identifier: GPL-3.0-or-later
//! Parsing, validation and canonical writing of GNU ddrescue mapfiles.
//!
//! # Provenance
//!
//! Written from the public GNU ddrescue manual, version 1.30 (1 January 2026):
//! - chapter 8, "Mapfile structure": the three parts (heading comments, status line,
//!   list of data blocks), the comment rule (`#` at the start of a line or after
//!   whitespace), the status-line and block-line fields, both tables of status
//!   characters, the rule that blocks are contiguous and non-overlapping, the number
//!   syntax (decimal, hexadecimal or octal as C++ integer constants; `current_pass`
//!   decimal only), and the layout of the example mapfile;
//! - chapter 2, "Basic concepts": a block's end is its start plus its size.
//!
//! No ddrescue source code was read. Test inputs were written by hand.
//!
//! # What is kept
//!
//! The parser keeps the heading comments (the comment lines before the status
//! line), the status line and the blocks. The canonical writer emits the heading
//! comments, then the two column-header comments, the status line and the blocks in
//! hexadecimal, laid out like the manual's example. Comments after the status line
//! and trailing comments on data lines are informational only and are dropped.
//!
//! The manual's `-L/--loose-domain` mode accepts unordered or gapped synthetic
//! mapfiles; this parser does not. It accepts only the normal, contiguous form.

use std::fmt::{self, Write as _};
use std::io;
use std::path::Path;

use serde::Serialize;

/// Status of one block in the list of data blocks (manual chapter 8, second table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BlockStatus {
    /// `?`: non-tried block.
    NonTried,
    /// `*`: failed block, non-trimmed.
    NonTrimmed,
    /// `/`: failed block, non-scraped.
    NonScraped,
    /// `-`: failed block, bad sector(s).
    BadSector,
    /// `+`: finished block.
    Finished,
}

impl BlockStatus {
    /// All block statuses, from best to worst by [`BlockStatus::severity`].
    pub const ALL: [BlockStatus; 5] = [
        BlockStatus::Finished,
        BlockStatus::NonTried,
        BlockStatus::NonScraped,
        BlockStatus::NonTrimmed,
        BlockStatus::BadSector,
    ];

    /// Parse a mapfile status character.
    pub fn from_char(c: char) -> Option<Self> {
        Some(match c {
            '?' => BlockStatus::NonTried,
            '*' => BlockStatus::NonTrimmed,
            '/' => BlockStatus::NonScraped,
            '-' => BlockStatus::BadSector,
            '+' => BlockStatus::Finished,
            _ => return None,
        })
    }

    /// The mapfile status character.
    pub fn as_char(self) -> char {
        match self {
            BlockStatus::NonTried => '?',
            BlockStatus::NonTrimmed => '*',
            BlockStatus::NonScraped => '/',
            BlockStatus::BadSector => '-',
            BlockStatus::Finished => '+',
        }
    }

    /// The meaning given in the manual.
    pub fn description(self) -> &'static str {
        match self {
            BlockStatus::NonTried => "non-tried",
            BlockStatus::NonTrimmed => "failed, non-trimmed",
            BlockStatus::NonScraped => "failed, non-scraped",
            BlockStatus::BadSector => "failed, bad sector(s)",
            BlockStatus::Finished => "finished",
        }
    }

    /// How bad the status is, for "worst status" summaries (0 = best).
    ///
    /// Finished is best. Non-tried comes next, because nothing has failed there yet.
    /// The failed states follow in reverse order of processing (manual chapter 4: a
    /// sector goes non-tried, non-trimmed, non-scraped, bad-sector): non-scraped
    /// areas are usually what trimming left over, non-trimmed areas are whole
    /// failed large reads, and bad-sector areas failed a single-sector read.
    pub fn severity(self) -> u8 {
        match self {
            BlockStatus::Finished => 0,
            BlockStatus::NonTried => 1,
            BlockStatus::NonScraped => 2,
            BlockStatus::NonTrimmed => 3,
            BlockStatus::BadSector => 4,
        }
    }
}

/// The operation recorded in the status line (manual chapter 8, first table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// `?`: copying non-tried blocks.
    Copying,
    /// `*`: trimming non-trimmed blocks.
    Trimming,
    /// `%`: sweeping non-tried blocks.
    Sweeping,
    /// `/`: scraping non-scraped blocks.
    Scraping,
    /// `-`: retrying bad sectors.
    Retrying,
    /// `F`: filling the blocks specified.
    Filling,
    /// `G`: generating an approximate mapfile.
    Generating,
    /// `+`: finished.
    Finished,
}

impl Phase {
    /// Parse a status-line status character.
    pub fn from_char(c: char) -> Option<Self> {
        Some(match c {
            '?' => Phase::Copying,
            '*' => Phase::Trimming,
            '%' => Phase::Sweeping,
            '/' => Phase::Scraping,
            '-' => Phase::Retrying,
            'F' => Phase::Filling,
            'G' => Phase::Generating,
            '+' => Phase::Finished,
            _ => return None,
        })
    }

    /// The status-line status character.
    pub fn as_char(self) -> char {
        match self {
            Phase::Copying => '?',
            Phase::Trimming => '*',
            Phase::Sweeping => '%',
            Phase::Scraping => '/',
            Phase::Retrying => '-',
            Phase::Filling => 'F',
            Phase::Generating => 'G',
            Phase::Finished => '+',
        }
    }
}

/// The status line: where ddrescue was and what it was doing when it last saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CurrentStatus {
    /// Position being tried in the input file.
    pub pos: u64,
    /// Current operation.
    pub phase: Phase,
    /// Current pass within the phase. Absent in mapfiles that omit the field.
    pub pass: Option<u32>,
}

/// One entry in the list of data blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Block {
    /// Starting position in the input file, in bytes.
    pub pos: u64,
    /// Size in bytes; always greater than zero in a valid mapfile.
    pub size: u64,
    /// Block status.
    pub status: BlockStatus,
}

impl Block {
    /// End of the block (start plus size), exclusive.
    pub fn end(&self) -> u64 {
        self.pos.saturating_add(self.size)
    }
}

/// A parsed and validated mapfile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mapfile {
    /// Heading comment lines, each including its leading `#`.
    pub comments: Vec<String>,
    /// The status line.
    pub current: CurrentStatus,
    /// The list of data blocks: sorted, contiguous, non-empty sizes.
    pub blocks: Vec<Block>,
}

/// What is wrong with a mapfile.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// No status line was found.
    MissingStatusLine,
    /// A line has the wrong number of fields.
    FieldCount {
        /// Accepted field counts, e.g. "3" or "2 or 3".
        expected: &'static str,
        /// Number found.
        found: usize,
    },
    /// A position or size is not a valid non-negative integer.
    InvalidNumber(String),
    /// The current pass is not a decimal integer.
    InvalidPass(String),
    /// Unknown status character.
    InvalidStatus(String),
    /// A block has size zero.
    ZeroSize,
    /// A block's end does not fit in 64 bits.
    Overflow,
    /// A block does not start where the previous one ended.
    Gap {
        /// End of the previous block.
        expected: u64,
        /// Start of this block.
        found: u64,
    },
    /// A block starts before the previous one ended.
    Overlap {
        /// End of the previous block.
        expected: u64,
        /// Start of this block.
        found: u64,
    },
}

/// A mapfile error with its location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapfileError {
    /// 1-based line number when parsing text, or `None` for errors in blocks built
    /// in memory (see [`Mapfile::from_blocks`]) and for a missing status line.
    pub line: Option<usize>,
    /// For blocks built in memory, the 0-based index of the offending block.
    pub block: Option<usize>,
    /// The problem.
    pub kind: ErrorKind,
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ErrorKind::MissingStatusLine => write!(f, "no status line found"),
            ErrorKind::FieldCount { expected, found } => {
                write!(f, "expected {expected} fields, found {found}")
            }
            ErrorKind::InvalidNumber(t) => write!(f, "invalid number {t:?}"),
            ErrorKind::InvalidPass(t) => write!(f, "invalid current pass {t:?} (must be decimal)"),
            ErrorKind::InvalidStatus(t) => write!(f, "invalid status character {t:?}"),
            ErrorKind::ZeroSize => write!(f, "block has size zero"),
            ErrorKind::Overflow => write!(f, "block end exceeds 2^64"),
            ErrorKind::Gap { expected, found } => write!(
                f,
                "gap: block starts at {found:#x} but the previous block ended at {expected:#x}"
            ),
            ErrorKind::Overlap { expected, found } => write!(
                f,
                "overlap: block starts at {found:#x} but the previous block ended at {expected:#x}"
            ),
        }
    }
}

impl fmt::Display for MapfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(line) = self.line {
            write!(f, "line {line}: ")?;
        } else if let Some(block) = self.block {
            write!(f, "block {block}: ")?;
        }
        write!(f, "{}", self.kind)
    }
}

impl std::error::Error for MapfileError {}

/// Error from [`Mapfile::load`].
#[derive(Debug)]
pub enum LoadError {
    /// The file could not be read.
    Io(io::Error),
    /// The file is not a valid mapfile.
    Parse(MapfileError),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Io(e) => write!(f, "cannot read mapfile: {e}"),
            LoadError::Parse(e) => write!(f, "invalid mapfile: {e}"),
        }
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LoadError::Io(e) => Some(e),
            LoadError::Parse(e) => Some(e),
        }
    }
}

/// Parse a non-negative integer written as a C++ integer constant: `0x`/`0X` then
/// hexadecimal digits, `0` then octal digits, or decimal digits. Suffixes and digit
/// separators are not accepted.
pub fn parse_number(tok: &str) -> Option<u64> {
    let (digits, radix) = if let Some(h) = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X"))
    {
        (h, 16)
    } else if tok.len() > 1 && tok.starts_with('0') {
        (&tok[1..], 8)
    } else {
        (tok, 10)
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    u64::from_str_radix(digits, radix).ok()
}

/// Split a line at the first `#` that starts the line or follows whitespace.
fn split_comment(line: &str) -> (&str, Option<&str>) {
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return (&line[..i], Some(&line[i..]));
        }
    }
    (line, None)
}

/// Whether a comment is one of the column headers the writer regenerates.
fn is_column_header(comment: &str) -> bool {
    let words: Vec<&str> = comment.trim_start_matches('#').split_whitespace().collect();
    matches!(
        words.as_slice(),
        ["current_pos", "current_status"]
            | ["current_pos", "current_status", "current_pass"]
            | ["pos", "size", "status"]
    )
}

fn single_char(tok: &str) -> Option<char> {
    let mut it = tok.chars();
    match (it.next(), it.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

/// Checks one block against the end of the previous block; returns its end.
fn check_block(prev_end: Option<u64>, block: &Block) -> Result<u64, ErrorKind> {
    if block.size == 0 {
        return Err(ErrorKind::ZeroSize);
    }
    let end = block
        .pos
        .checked_add(block.size)
        .ok_or(ErrorKind::Overflow)?;
    if let Some(expected) = prev_end {
        if block.pos > expected {
            return Err(ErrorKind::Gap {
                expected,
                found: block.pos,
            });
        }
        if block.pos < expected {
            return Err(ErrorKind::Overlap {
                expected,
                found: block.pos,
            });
        }
    }
    Ok(end)
}

impl Mapfile {
    /// Parse and validate mapfile text.
    pub fn parse(text: &str) -> Result<Self, MapfileError> {
        let err = |line: usize, kind| MapfileError {
            line: Some(line),
            block: None,
            kind,
        };
        let mut comments = Vec::new();
        let mut current: Option<CurrentStatus> = None;
        let mut blocks = Vec::new();
        let mut prev_end = None;

        for (idx, raw) in text.lines().enumerate() {
            let lineno = idx + 1;
            let (data, comment) = split_comment(raw);
            let fields: Vec<&str> = data.split_whitespace().collect();
            if fields.is_empty() {
                if let (None, Some(c)) = (&current, comment) {
                    if !is_column_header(c) {
                        comments.push(c.trim_end().to_string());
                    }
                }
                continue;
            }
            let number = |tok: &str| {
                parse_number(tok).ok_or_else(|| err(lineno, ErrorKind::InvalidNumber(tok.into())))
            };
            if current.is_none() {
                if !(2..=3).contains(&fields.len()) {
                    let found = fields.len();
                    return Err(err(
                        lineno,
                        ErrorKind::FieldCount {
                            expected: "2 or 3",
                            found,
                        },
                    ));
                }
                let pos = number(fields[0])?;
                let phase = single_char(fields[1])
                    .and_then(Phase::from_char)
                    .ok_or_else(|| err(lineno, ErrorKind::InvalidStatus(fields[1].into())))?;
                let pass = match fields.get(2) {
                    None => None,
                    Some(t) if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) => Some(
                        t.parse()
                            .map_err(|_| err(lineno, ErrorKind::InvalidPass((*t).into())))?,
                    ),
                    Some(t) => return Err(err(lineno, ErrorKind::InvalidPass((*t).into()))),
                };
                current = Some(CurrentStatus { pos, phase, pass });
                continue;
            }
            if fields.len() != 3 {
                let found = fields.len();
                return Err(err(
                    lineno,
                    ErrorKind::FieldCount {
                        expected: "3",
                        found,
                    },
                ));
            }
            let pos = number(fields[0])?;
            let size = number(fields[1])?;
            let status = single_char(fields[2])
                .and_then(BlockStatus::from_char)
                .ok_or_else(|| err(lineno, ErrorKind::InvalidStatus(fields[2].into())))?;
            let block = Block { pos, size, status };
            prev_end = Some(check_block(prev_end, &block).map_err(|k| err(lineno, k))?);
            blocks.push(block);
        }

        let current = current.ok_or(MapfileError {
            line: None,
            block: None,
            kind: ErrorKind::MissingStatusLine,
        })?;
        Ok(Mapfile {
            comments,
            current,
            blocks,
        })
    }

    /// Every problem in mapfile text, in line order (empty when
    /// [`Mapfile::parse`] would succeed). Unlike `parse`, this goes on after an
    /// error: a block line that parses but does not join the previous block is
    /// reported and checking resumes from its end; a bad status line is reported
    /// and the following lines are still checked as blocks.
    pub fn check_all(text: &str) -> Vec<MapfileError> {
        let mut errors = Vec::new();
        let err = |line: usize, kind| MapfileError {
            line: Some(line),
            block: None,
            kind,
        };
        let mut seen_status = false;
        let mut prev_end = None;
        for (idx, raw) in text.lines().enumerate() {
            let lineno = idx + 1;
            let fields: Vec<&str> = split_comment(raw).0.split_whitespace().collect();
            if fields.is_empty() {
                continue;
            }
            let number = |tok: &str| {
                parse_number(tok).ok_or_else(|| err(lineno, ErrorKind::InvalidNumber(tok.into())))
            };
            if !seen_status {
                seen_status = true;
                if !(2..=3).contains(&fields.len()) {
                    errors.push(err(
                        lineno,
                        ErrorKind::FieldCount {
                            expected: "2 or 3",
                            found: fields.len(),
                        },
                    ));
                    continue;
                }
                if let Err(e) = number(fields[0]) {
                    errors.push(e);
                }
                if single_char(fields[1]).and_then(Phase::from_char).is_none() {
                    errors.push(err(lineno, ErrorKind::InvalidStatus(fields[1].into())));
                }
                if let Some(t) = fields.get(2) {
                    if t.is_empty()
                        || !t.bytes().all(|b| b.is_ascii_digit())
                        || t.parse::<u32>().is_err()
                    {
                        errors.push(err(lineno, ErrorKind::InvalidPass((*t).into())));
                    }
                }
                continue;
            }
            if fields.len() != 3 {
                errors.push(err(
                    lineno,
                    ErrorKind::FieldCount {
                        expected: "3",
                        found: fields.len(),
                    },
                ));
                continue;
            }
            let pos = number(fields[0]);
            let size = number(fields[1]);
            let status = single_char(fields[2]).and_then(BlockStatus::from_char);
            let (pos, size) = match (pos, size) {
                (Ok(p), Ok(s)) => (p, s),
                (p, s) => {
                    errors.extend(p.err());
                    errors.extend(s.err());
                    if status.is_none() {
                        errors.push(err(lineno, ErrorKind::InvalidStatus(fields[2].into())));
                    }
                    prev_end = None;
                    continue;
                }
            };
            let Some(status) = status else {
                errors.push(err(lineno, ErrorKind::InvalidStatus(fields[2].into())));
                prev_end = pos.checked_add(size);
                continue;
            };
            let block = Block { pos, size, status };
            match check_block(prev_end, &block) {
                Ok(end) => prev_end = Some(end),
                Err(k) => {
                    errors.push(err(lineno, k));
                    prev_end = block.pos.checked_add(block.size);
                }
            }
        }
        if !seen_status {
            errors.push(MapfileError {
                line: None,
                block: None,
                kind: ErrorKind::MissingStatusLine,
            });
        }
        errors
    }

    /// Read, parse and validate a mapfile from disk. The path must be a regular file;
    /// this function only reads it.
    pub fn load(path: &Path) -> Result<Self, LoadError> {
        let text = std::fs::read_to_string(path).map_err(LoadError::Io)?;
        Mapfile::parse(&text).map_err(LoadError::Parse)
    }

    /// Build a mapfile from blocks, validating them as the parser would.
    pub fn from_blocks(current: CurrentStatus, blocks: Vec<Block>) -> Result<Self, MapfileError> {
        let map = Mapfile {
            comments: Vec::new(),
            current,
            blocks,
        };
        map.validate()?;
        Ok(map)
    }

    /// Check that the blocks are non-empty, contiguous and non-overlapping.
    pub fn validate(&self) -> Result<(), MapfileError> {
        let mut prev_end = None;
        for (i, b) in self.blocks.iter().enumerate() {
            prev_end = Some(check_block(prev_end, b).map_err(|kind| MapfileError {
                line: None,
                block: Some(i),
                kind,
            })?);
        }
        Ok(())
    }

    /// Start of the first block (0 when there are no blocks).
    pub fn domain_start(&self) -> u64 {
        self.blocks.first().map_or(0, |b| b.pos)
    }

    /// End of the last block (0 when there are no blocks).
    pub fn domain_end(&self) -> u64 {
        self.blocks.last().map_or(0, Block::end)
    }

    /// Bytes covered by the block list.
    pub fn domain_size(&self) -> u64 {
        self.domain_end() - self.domain_start()
    }

    /// Whether any block has been tried (status other than non-tried).
    pub fn has_progress(&self) -> bool {
        self.blocks
            .iter()
            .any(|b| b.status != BlockStatus::NonTried)
    }

    /// The canonical text form: heading comments, column headers, status line and
    /// blocks, with numbers in upper-case hexadecimal as in the manual's example.
    pub fn to_canonical_string(&self) -> String {
        let mut out = String::with_capacity(64 + self.comments.len() * 48 + self.blocks.len() * 32);
        for c in &self.comments {
            out.push_str(c);
            out.push('\n');
        }
        let cur = &self.current;
        // Writing to a String cannot fail.
        let _ = match cur.pass {
            Some(pass) => writeln!(
                out,
                "# current_pos  current_status  current_pass\n0x{:08X}     {}               {}",
                cur.pos,
                cur.phase.as_char(),
                pass
            ),
            None => writeln!(
                out,
                "# current_pos  current_status\n0x{:08X}     {}",
                cur.pos,
                cur.phase.as_char()
            ),
        };
        out.push_str("#      pos        size  status\n");
        for b in &self.blocks {
            let _ = writeln!(
                out,
                "0x{:08X}  0x{:08X}  {}",
                b.pos,
                b.size,
                b.status.as_char()
            );
        }
        out
    }
}

impl fmt::Display for Mapfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_canonical_string())
    }
}

impl std::str::FromStr for Mapfile {
    type Err = MapfileError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Mapfile::parse(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(parse_number("0"), Some(0));
        assert_eq!(parse_number("1234"), Some(1234));
        assert_eq!(parse_number("0x1F"), Some(31));
        assert_eq!(parse_number("0XaB"), Some(0xab));
        assert_eq!(parse_number("0777"), Some(0o777));
        assert_eq!(parse_number("00"), Some(0));
        assert_eq!(parse_number("018"), None);
        assert_eq!(parse_number("0x"), None);
        assert_eq!(parse_number("+5"), None);
        assert_eq!(parse_number("-5"), None);
        assert_eq!(parse_number("12a"), None);
        assert_eq!(parse_number(""), None);
        assert_eq!(parse_number("0xFFFFFFFFFFFFFFFF"), Some(u64::MAX));
        assert_eq!(parse_number("0x10000000000000000"), None);
    }

    #[test]
    fn comment_split() {
        assert_eq!(split_comment("# x"), ("", Some("# x")));
        assert_eq!(split_comment("0 ? 1 # c"), ("0 ? 1 ", Some("# c")));
        assert_eq!(split_comment("0 ?#1"), ("0 ?#1", None));
        assert_eq!(split_comment("0\t#c"), ("0\t", Some("#c")));
    }

    #[test]
    fn severity_order_matches_all() {
        let s: Vec<u8> = BlockStatus::ALL.iter().map(|s| s.severity()).collect();
        assert_eq!(s, vec![0, 1, 2, 3, 4]);
        for st in BlockStatus::ALL {
            assert_eq!(BlockStatus::from_char(st.as_char()), Some(st));
        }
    }
}
