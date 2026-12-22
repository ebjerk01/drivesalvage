// SPDX-License-Identifier: GPL-3.0-or-later
//! Identity-string patterns of the database: `*` (any run of characters) and `?`
//! (one character), case-insensitive, after trimming and collapsing runs of
//! white space (drives pad identity strings with spaces, INQUIRY product names
//! often carry several). No other metacharacters: a pattern is easy to read and
//! cannot be expensive (the matcher is linear-time backtracking over `*`).
//!
//! Provenance: original code.

/// Trims, collapses white space and lower-cases `s`.
pub fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for w in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    out.to_lowercase()
}

/// Whether `text` matches `pattern` (both normalized first).
pub fn matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = normalize(pattern).chars().collect();
    let t: Vec<char> = normalize(text).chars().collect();
    // Iterative wildcard match with one backtrack point (classic two-pointer).
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Whether any pattern matches.
pub fn any(patterns: &[String], text: &str) -> bool {
    patterns.iter().any(|p| matches(p, text))
}

/// The literal characters of a pattern (without wildcards), for validation.
pub fn literal_len(pattern: &str) -> usize {
    normalize(pattern)
        .chars()
        .filter(|c| *c != '*' && *c != '?' && *c != ' ')
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards() {
        assert!(matches("SATAFIRM*S11", "SATAFIRM   S11"));
        assert!(matches("satafirm s11", "  SATAFIRM   S11  "));
        assert!(matches("*PX-760A*", "DVDR   PX-760A"));
        assert!(matches("BW-16D1HT*", "BW-16D1HT"));
        assert!(matches("M4-CT???M4SSD2", "M4-CT256M4SSD2"));
        assert!(!matches("M4-CT???M4SSD2", "M4-CT2560M4SSD2"));
        assert!(!matches("abc", "abcd"));
        assert!(matches("a*b*c", "axxbyyc"));
        assert!(!matches("a*b*c", "axxbyy"));
        assert!(matches("*", ""));
        assert!(matches("", ""));
        assert!(!matches("", "x"));
        assert_eq!(literal_len("*PX-760A*"), 7);
    }

    #[test]
    fn pathological_patterns_are_fast() {
        let p = "*a*a*a*a*a*a*a*a*a*a*b";
        let t = "a".repeat(5000);
        assert!(!matches(p, &t));
    }
}
