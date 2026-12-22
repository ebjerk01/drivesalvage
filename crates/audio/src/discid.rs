// SPDX-License-Identifier: GPL-3.0-or-later
//! The MusicBrainz disc ID of an audio CD, from its table of contents.
//!
//! Provenance: the public algorithm on musicbrainz.org/doc/Disc_ID_Calculation:
//! SHA-1 over the first and last audio track numbers (`%02X`), the lead-out
//! offset and 99 track offsets (`%08X`, unused ones 0; offsets are LBA + 150),
//! encoded in base64 (RFC 4648) with `+/=` replaced by `._-`. On a disc with
//! a data session after the audio (Enhanced CD) the lead-out is the data
//! track's offset minus 11400. Tested against the page's two worked examples.
//! SHA-1 through the RustCrypto `sha1` crate (FIPS 180-4).

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::disc::DiscInfo;

/// Frames between the end of the audio session and a following data
/// session's first track, as MusicBrainz counts them.
pub const DATA_SESSION_GAP: i64 = 11_400;

/// The audio part of a TOC, in MusicBrainz terms (offsets include the
/// 150-frame lead-in).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Toc {
    pub first: u8,
    pub last: u8,
    /// Lead-out offset.
    pub leadout: u32,
    /// Offsets of tracks `first..=last`.
    pub offsets: Vec<u32>,
}

impl Toc {
    /// From track starts (`number`, start LBA, is audio, session) and the
    /// lead-out LBA of the last session. Data tracks are left out; a data
    /// track after the audio moves the lead-out to its start minus 11400.
    pub fn from_tracks(tracks: &[(u8, i64, bool, u8)], leadout_lba: i64) -> Result<Toc, String> {
        let audio: Vec<_> = tracks.iter().filter(|t| t.2).collect();
        let (Some(first), Some(last)) = (audio.first(), audio.last()) else {
            return Err("no audio tracks".into());
        };
        if audio
            .windows(2)
            .any(|w| w[1].0 != w[0].0 + 1 || w[1].1 <= w[0].1)
        {
            return Err("the audio tracks are not consecutive".into());
        }
        let data_after = tracks.iter().find(|t| !t.2 && t.0 > last.0);
        let lead = match data_after {
            Some(d) => d.1 - DATA_SESSION_GAP,
            None => leadout_lba,
        };
        if lead <= last.1 || lead + 150 > u32::MAX as i64 || first.1 < -150 {
            return Err("bad lead-out in the TOC".into());
        }
        if last.0 > 99 || first.0 == 0 {
            return Err("track numbers must be 1-99".into());
        }
        Ok(Toc {
            first: first.0,
            last: last.0,
            leadout: (lead + 150) as u32,
            offsets: audio.iter().map(|t| (t.1 + 150) as u32).collect(),
        })
    }

    /// From a disc read with `read_disc`.
    pub fn from_disc(d: &DiscInfo) -> Result<Toc, String> {
        let t: Vec<_> = d
            .tracks
            .iter()
            .map(|t| (t.number, t.start, t.audio, t.session))
            .collect();
        Toc::from_tracks(&t, d.leadout)
    }

    /// From the MusicBrainz TOC text: `FIRST LAST LEADOUT OFFSET...`
    /// (spaces or `+`).
    pub fn parse(s: &str) -> Result<Toc, String> {
        let n: Vec<u32> = s
            .split([' ', '+', ','])
            .filter(|x| !x.is_empty())
            .map(|x| x.parse::<u32>())
            .collect::<Result<_, _>>()
            .map_err(|_| format!("TOC '{s}': numbers only"))?;
        if n.len() < 4 || n[0] == 0 || n[1] < n[0] || n[1] > 99 {
            return Err(format!("TOC '{s}': FIRST LAST LEADOUT OFFSET... expected"));
        }
        let count = (n[1] - n[0] + 1) as usize;
        if n.len() != 3 + count {
            return Err(format!("TOC '{s}': {count} track offsets expected"));
        }
        let t = Toc {
            first: n[0] as u8,
            last: n[1] as u8,
            leadout: n[2],
            offsets: n[3..].to_vec(),
        };
        if t.offsets.windows(2).any(|w| w[1] <= w[0])
            || t.leadout <= *t.offsets.last().unwrap_or(&0)
        {
            return Err(format!(
                "TOC '{s}': offsets must increase up to the lead-out"
            ));
        }
        Ok(t)
    }

    /// The disc ID (28 characters).
    pub fn disc_id(&self) -> String {
        let mut s = format!("{:02X}{:02X}{:08X}", self.first, self.last, self.leadout);
        for i in 0..99usize {
            let o = (i + 1)
                .checked_sub(self.first as usize)
                .and_then(|k| self.offsets.get(k))
                .filter(|_| i + 1 >= self.first as usize);
            s.push_str(&format!("{:08X}", o.copied().unwrap_or(0)));
        }
        drivesalvage_net::base64::encode(&Sha1::digest(s.as_bytes()))
            .replace('+', ".")
            .replace('/', "_")
            .replace('=', "-")
    }

    /// The `toc` parameter of a lookup: `FIRST+LAST+LEADOUT+OFFSET...`.
    pub fn param(&self) -> String {
        let mut v = vec![
            self.first.to_string(),
            self.last.to_string(),
            self.leadout.to_string(),
        ];
        v.extend(self.offsets.iter().map(u32::to_string));
        v.join("+")
    }

    /// Length of track `i` (0-based) in milliseconds.
    pub fn track_ms(&self, i: usize) -> Option<u64> {
        let a = *self.offsets.get(i)?;
        let b = self.offsets.get(i + 1).copied().unwrap_or(self.leadout);
        Some(u64::from(b.saturating_sub(a)) * 1000 / 75)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn musicbrainz_documented_examples() {
        // musicbrainz.org/doc/Disc_ID_Calculation, example 1 (6 audio tracks).
        let t = Toc::from_tracks(
            &[
                (1, 0, true, 1),
                (2, 15213, true, 1),
                (3, 32164, true, 1),
                (4, 46442, true, 1),
                (5, 63264, true, 1),
                (6, 80339, true, 1),
            ],
            95312,
        )
        .unwrap();
        assert_eq!(t.leadout, 95462);
        assert_eq!(t.offsets, vec![150, 15363, 32314, 46592, 63414, 80489]);
        assert_eq!(t.disc_id(), "49HHV7Eb8UKF3aQiNmu1GR8vKTY-");
        assert_eq!(t.param(), "1+6+95462+150+15363+32314+46592+63414+80489");
        assert_eq!(
            Toc::parse("1 6 95462 150 15363 32314 46592 63414 80489").unwrap(),
            t
        );
        // Example 2: 7 audio tracks and a data track (LBA 125824) in a second
        // session.
        let t = Toc::from_tracks(
            &[
                (1, 0, true, 1),
                (2, 13959, true, 1),
                (3, 33436, true, 1),
                (4, 52927, true, 1),
                (5, 65631, true, 1),
                (6, 77742, true, 1),
                (7, 99024, true, 1),
                (8, 125824, false, 2),
            ],
            140000,
        );
        // The page gives the data track's offset 125824 + 150 - 11400 = 114574
        // as the lead-out, i.e. the data track starts at LBA 125824.
        let t = t.unwrap();
        assert_eq!(t.leadout, 114574);
        assert_eq!(t.disc_id(), "BPnh1KU.hea1C.KMYWLGZkHJr0w-");
        assert_eq!(t.track_ms(0), Some(13959 * 1000 / 75));
    }

    #[test]
    fn bad_tocs() {
        for s in [
            "",
            "1",
            "1 2 3",
            "0 1 100 150",
            "1 2 1000 150",
            "1 1 100 150",
            "1 2 900 500 400",
            "a b c d",
            "1 100 1 1",
        ] {
            assert!(Toc::parse(s).is_err(), "{s}");
        }
        assert!(Toc::from_tracks(&[(1, 0, false, 1)], 100).is_err());
        assert!(Toc::from_tracks(&[(1, 0, true, 1), (3, 50, true, 1)], 100).is_err());
        assert!(Toc::from_tracks(&[(1, 0, true, 1)], 0).is_err());
    }
}
