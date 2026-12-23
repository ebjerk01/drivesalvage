// SPDX-License-Identifier: GPL-3.0-or-later
//! Include and exclude patterns.
//!
//! - `*` matches any run of characters except `/`; `?` one such character;
//!   `[abc]`, `[a-z]` and `[!a-z]` one character of (or not of) a set;
//!   `**` as a whole path component matches any number of components;
//!   `\` makes the next character literal.
//! - A pattern without `/` matches the **name** of a file or folder at any
//!   depth (`*.tmp`, `node_modules`).
//! - A pattern with `/` matches the whole **absolute path**
//!   (`/home/me/Photos/cache/**`, `**/build/*.o`).
//!
//! Provenance: original code after the shell pattern rules of POSIX.1-2017
//! XCU 2.13 ("Pattern Matching Notation"), with `**` as in common practice
//! (gitignore(5) documentation).

/// One compiled pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    text: String,
    /// Match the whole path (the pattern has a `/`), else the name.
    anchored: bool,
    parts: Vec<String>,
}

impl Pattern {
    pub fn new(s: &str) -> Result<Pattern, String> {
        if s.is_empty() {
            return Err("an empty pattern".into());
        }
        let anchored = s.contains('/');
        let parts = if anchored {
            s.split('/')
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .collect()
        } else {
            vec![s.to_owned()]
        };
        for p in &parts {
            check_brackets(p).map_err(|e| format!("pattern '{s}': {e}"))?;
        }
        Ok(Pattern {
            text: s.to_owned(),
            anchored,
            parts,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether the pattern matches `path` (absolute, `/`-separated).
    pub fn matches(&self, path: &str) -> bool {
        if !self.anchored {
            let name = path.rsplit('/').next().unwrap_or(path);
            return component(self.parts[0].as_bytes(), name.as_bytes());
        }
        let comps: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let pat: Vec<&str> = self.parts.iter().map(String::as_str).collect();
        // A pattern that does not start with `/` may match below any folder.
        if !self.text.starts_with('/') {
            return (0..=comps.len()).any(|i| components(&pat, &comps[i..]));
        }
        components(&pat, &comps)
    }
}

fn check_brackets(p: &str) -> Result<(), String> {
    let b = p.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'[' => match class_end(b, i) {
                Some(e) => i = e + 1,
                None => return Err("'[' without ']'".into()),
            },
            _ => i += 1,
        }
    }
    Ok(())
}

/// The index of the `]` closing the class that starts at `b[start] == '['`.
fn class_end(b: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    if b.get(i) == Some(&b'!') || b.get(i) == Some(&b'^') {
        i += 1;
    }
    // A `]` right at the start is a member.
    if b.get(i) == Some(&b']') {
        i += 1;
    }
    while i < b.len() {
        if b[i] == b']' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Matches path components with `**`.
fn components(pat: &[&str], path: &[&str]) -> bool {
    match pat.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|i| components(rest, &path[i..])),
        Some((p, rest)) => match path.split_first() {
            Some((c, prest)) => component(p.as_bytes(), c.as_bytes()) && components(rest, prest),
            None => false,
        },
    }
}

/// Matches one component (no `/`) with `*`, `?`, classes and escapes.
/// Iterative with one backtrack point: linear-ish, no recursion blow-up.
fn component(p: &[u8], s: &[u8]) -> bool {
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() {
            match p[pi] {
                b'*' => {
                    star = Some((pi, si));
                    pi += 1;
                    continue;
                }
                b'?' => {
                    pi += 1;
                    si += 1;
                    continue;
                }
                b'[' => {
                    if let Some(end) = class_end(p, pi) {
                        if class_matches(&p[pi + 1..end], s[si]) {
                            pi = end + 1;
                            si += 1;
                            continue;
                        }
                    } else if s[si] == b'[' {
                        pi += 1;
                        si += 1;
                        continue;
                    }
                }
                b'\\' if pi + 1 < p.len() => {
                    if p[pi + 1] == s[si] {
                        pi += 2;
                        si += 1;
                        continue;
                    }
                }
                c => {
                    if c == s[si] {
                        pi += 1;
                        si += 1;
                        continue;
                    }
                }
            }
        }
        match star {
            Some((sp, ss)) => {
                pi = sp + 1;
                si = ss + 1;
                star = Some((sp, ss + 1));
            }
            None => return false,
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

fn class_matches(set: &[u8], c: u8) -> bool {
    let (neg, set) = match set.first() {
        Some(b'!' | b'^') => (true, &set[1..]),
        _ => (false, set),
    };
    let mut hit = false;
    let mut i = 0;
    while i < set.len() {
        if i + 2 < set.len() && set[i + 1] == b'-' {
            if (set[i]..=set[i + 2]).contains(&c) {
                hit = true;
            }
            i += 3;
        } else {
            if set[i] == c {
                hit = true;
            }
            i += 1;
        }
    }
    hit != neg
}

/// Include and exclude rules of a backup.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub include: Vec<Pattern>,
    pub exclude: Vec<Pattern>,
}

impl Filter {
    pub fn new(include: &[String], exclude: &[String]) -> Result<Filter, String> {
        Ok(Filter {
            include: include
                .iter()
                .map(|s| Pattern::new(s))
                .collect::<Result<_, _>>()?,
            exclude: exclude
                .iter()
                .map(|s| Pattern::new(s))
                .collect::<Result<_, _>>()?,
        })
    }

    /// Whether `path` is excluded (folders: with everything in them).
    pub fn excluded(&self, path: &str) -> bool {
        self.exclude.iter().any(|p| p.matches(path))
    }

    /// Whether a file at `path` is wanted by the include rules (all files
    /// when there are none).
    pub fn included(&self, path: &str) -> bool {
        self.include.is_empty() || self.include.iter().any(|p| p.matches(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(p: &str, s: &str) -> bool {
        Pattern::new(p).unwrap().matches(s)
    }

    #[test]
    fn names_and_paths() {
        assert!(m("*.tmp", "/a/b/c.tmp"));
        assert!(!m("*.tmp", "/a/b.tmp/c"));
        assert!(m("node_modules", "/x/node_modules"));
        assert!(m("?.txt", "/a.txt"));
        assert!(!m("?.txt", "/ab.txt"));
        assert!(m("[a-c]x", "/bx"));
        assert!(!m("[!a-c]x", "/bx"));
        assert!(m("[]]", "/]"));
        assert!(m("\\*", "/*"));
        assert!(!m("\\*", "/a"));
        assert!(m("/home/*/cache/**", "/home/u/cache/x/y"));
        assert!(m("/home/*/cache/**", "/home/u/cache"));
        assert!(!m("/home/*/cache/**", "/home/u/v/cache/x"));
        assert!(m("**/build/*.o", "/p/q/build/a.o"));
        assert!(m("build/*.o", "/p/q/build/a.o"));
        assert!(!m("/build/*.o", "/p/build/a.o"));
        assert!(m("a*b*c", "/aXbYbZc"));
        assert!(!m("a*b*c", "/aXbYbZ"));
        assert!(Pattern::new("[abc").is_err());
        assert!(Pattern::new("").is_err());
    }

    #[test]
    fn hostile_patterns_terminate() {
        let p = Pattern::new(&"*a".repeat(50)).unwrap();
        assert!(!p.matches(&format!("/{}", "a".repeat(60) + "b")));
        let p = Pattern::new(&"**/".repeat(8)).unwrap();
        assert!(p.matches("/a/b/c"));
    }

    #[test]
    fn filter() {
        let f = Filter::new(&["*.jpg".into()], &["cache".into()]).unwrap();
        assert!(f.excluded("/p/cache"));
        assert!(f.included("/p/a.jpg"));
        assert!(!f.included("/p/a.png"));
        assert!(Filter::default().included("/x"));
    }
}
