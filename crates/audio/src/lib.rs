// SPDX-License-Identifier: GPL-3.0-or-later
//! Secure ripping of audio CDs (CD-DA).
//!
//! - [`disc`]: the table of contents, sessions, pregaps and index points (from
//!   the Q sub-channel), MCN, ISRC and CD-TEXT of the disc in a drive.
//! - [`rip`]: reads the audio with READ CD, C2 error pointers and the Q
//!   sub-channel, with read offset correction, in burst, test & copy or
//!   paranoid mode (re-reads and per-byte voting).
//! - [`session`]: a whole rip to WAV or FLAC files, a single-file image with a
//!   cue sheet, a rip log and a JSON report; never overwrites.
//! - [`verify`]: checks the files of a finished rip against its report.
//! - [`accuraterip`]: AccurateRip v1/v2 checksums, disc IDs and the database
//!   response format; the lookup is opt-in ([`accuraterip_fetch`]).
//! - [`discid`], [`musicbrainz`]: MusicBrainz disc IDs, and opt-in album and
//!   track names and cover art.
//! - [`flac`], [`md5`], [`wav`]: pure-Rust FLAC encoder/decoder and WAV.
//!
//! Provenance: original code; each module names its sources (MMC-6 READ CD and
//! ECMA-130 sub-channel Q, RFC 9639 FLAC, RFC 1321 MD5, the public AccurateRip
//! description, the RIFF/WAVE reference; MusicBrainz disc IDs and web service
//! after the public MusicBrainz documentation; HTTP through drivesalvage-net).

pub mod accuraterip;
pub mod compare;
pub mod disc;
pub mod discid;
pub mod flac;
pub mod http;
pub mod log;
pub mod md5;
pub mod musicbrainz;
pub mod rip;
pub mod session;
pub mod verify;
pub mod wav;

use std::time::Duration;

pub use disc::{read_disc, DiscInfo, DiscOptions, DriveInfo, TrackInfo};
pub use rip::{RipMode, RipOptions};
pub use session::{rip_disc, AudioFormat, OutputOptions, RipResult};

/// Fetches an AccurateRip database file over HTTP: `Ok(None)` when the disc is
/// not in the database (404). Only the disc ID (in the URL) is sent.
pub fn accuraterip_fetch(url: &str, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
    let (status, body) = http::get(url, timeout)?;
    match status {
        200 => Ok(Some(body)),
        404 => Ok(None),
        s => Err(format!("AccurateRip answered HTTP {s}")),
    }
}
