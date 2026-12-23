//! Filter / search language and selections.
//!
//! Space-separated terms must all match (AND). Inside a term, `|` separates alternatives (OR).
//!
//! | Term | Meaning |
//! | --- | --- |
//! | `steam` | name of the file or of a folder above it contains "steam" (case-insensitive) |
//! | `*.mp4\|*.mkv` | file name matches a glob (`*`, `?`) |
//! | `>1GB`, `<10MB` | file size (B, KB, MB, GB, TB; K/G/T and KiB-style spellings work too; 1 KB = 1024 B) |
//! | `>2y`, `<30d` | not modified for more / less than: `h`, `d`, `w`, `m` or `mo` (months), `y` |
//! | `-tmp` or `!tmp` | excludes matches of the term |
//!
//! Note: a lowercase `m` is months and an uppercase `M` is megabytes.

use crate::format::{DAY, YEAR};
use crate::tree::{NodeId, SizeMode, SpaceTree, NO_PARENT, ROOT};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pattern {
    /// Lowercase substring; matched against the file name and every folder name above it.
    Substr { text: String, bit: u8 },
    /// Lowercase glob matched against the file name.
    Glob(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmp {
    Gt,
    Lt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Term {
    Any(Vec<Pattern>),
    Size(Cmp, u64),
    Age(Cmp, u64),
    Not(Box<Term>),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Query {
    pub terms: Vec<Term>,
    substr: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub String);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Query {
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }
}

pub fn parse(input: &str) -> Result<Query, ParseError> {
    let mut q = Query::default();
    for raw in input.split_whitespace() {
        let (neg, tok) = match raw.strip_prefix('-').or_else(|| raw.strip_prefix('!')) {
            Some(rest) if !rest.is_empty() => (true, rest),
            _ => (false, raw),
        };
        let term = parse_term(tok, &mut q.substr)?;
        q.terms
            .push(if neg { Term::Not(Box::new(term)) } else { term });
    }
    if q.substr.len() > 64 {
        return Err(ParseError("too many search words (64 at most)".into()));
    }
    Ok(q)
}

fn parse_term(tok: &str, substr: &mut Vec<String>) -> Result<Term, ParseError> {
    if let Some((cmp, rest)) = tok
        .strip_prefix(">=")
        .map(|r| (Cmp::Gt, r))
        .or_else(|| tok.strip_prefix("<=").map(|r| (Cmp::Lt, r)))
        .or_else(|| tok.strip_prefix('>').map(|r| (Cmp::Gt, r)))
        .or_else(|| tok.strip_prefix('<').map(|r| (Cmp::Lt, r)))
    {
        return parse_quantity(rest).map(|q| match q {
            Quantity::Bytes(b) => Term::Size(cmp, b),
            Quantity::Secs(s) => Term::Age(cmp, s),
        });
    }
    let mut pats = Vec::new();
    for alt in tok.split('|').filter(|a| !a.is_empty()) {
        let lower = alt.to_lowercase();
        if lower.contains('*') || lower.contains('?') {
            pats.push(Pattern::Glob(lower));
        } else {
            let bit = match substr.iter().position(|s| *s == lower) {
                Some(i) => i,
                None => {
                    substr.push(lower.clone());
                    substr.len() - 1
                }
            };
            pats.push(Pattern::Substr {
                text: lower,
                bit: bit.min(63) as u8,
            });
        }
    }
    if pats.is_empty() {
        return Err(ParseError(format!("empty term `{tok}`")));
    }
    Ok(Term::Any(pats))
}

enum Quantity {
    Bytes(u64),
    Secs(u64),
}

fn parse_quantity(s: &str) -> Result<Quantity, ParseError> {
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let v: f64 = num
        .parse()
        .map_err(|_| ParseError(format!("`{s}` needs a number, like >1GB or >2y")))?;
    let bytes = |m: f64| Ok(Quantity::Bytes((v * m) as u64));
    let secs = |m: u64| Ok(Quantity::Secs((v * m as f64) as u64));
    const K: f64 = 1024.0;
    match unit {
        "" | "b" | "B" => bytes(1.0),
        "k" | "K" | "kb" | "KB" | "Kb" | "kB" | "KiB" | "kib" => bytes(K),
        "M" | "mb" | "MB" | "Mb" | "mB" | "MiB" | "mib" => bytes(K * K),
        "g" | "G" | "gb" | "GB" | "Gb" | "gB" | "GiB" | "gib" => bytes(K * K * K),
        "t" | "T" | "tb" | "TB" | "Tb" | "tB" | "TiB" | "tib" => bytes(K * K * K * K),
        "h" | "H" => secs(3600),
        "d" | "D" => secs(DAY),
        "w" | "W" => secs(7 * DAY),
        "m" | "mo" | "MO" | "Mo" => secs(YEAR / 12),
        "y" | "Y" => secs(YEAR),
        _ => Err(ParseError(format!(
            "unknown unit `{unit}` in `{s}` (use B/KB/MB/GB/TB or h/d/w/m/y)"
        ))),
    }
}

/// Glob with `*` and `?` (both already lowercase). Zero heap allocations.
pub fn glob_match(pat: &str, text: &str) -> bool {
    if pat.is_ascii() && text.is_ascii() {
        return glob_match_bytes(pat.as_bytes(), text.as_bytes());
    }
    glob_match_unicode(pat, text)
}

fn glob_match_bytes(p: &[u8], t: &[u8]) -> bool {
    // Fast path for the common `*.ext` suffix pattern.
    if p.len() >= 2 && p[0] == b'*' && !p[1..].contains(&b'*') && !p[1..].contains(&b'?') {
        return t.ends_with(&p[1..]);
    }
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

fn glob_match_unicode(pat: &str, text: &str) -> bool {
    let mut p_off = 0usize;
    let mut t_off = 0usize;
    let mut star: Option<(usize, usize)> = None;
    let p_bytes = pat.as_bytes();
    let t_bytes = text.as_bytes();
    while t_off < t_bytes.len() {
        let tc = text[t_off..].chars().next().expect("valid utf8");
        let pc = pat[p_off..].chars().next();
        if let Some(c) = pc {
            if c == '?' || c == tc {
                p_off += c.len_utf8();
                t_off += tc.len_utf8();
                continue;
            }
            if c == '*' {
                p_off += 1;
                star = Some((p_off, t_off));
                continue;
            }
        }
        if let Some((sp, st)) = star {
            let skipped = text[st..].chars().next().expect("valid utf8");
            let next_st = st + skipped.len_utf8();
            star = Some((sp, next_st));
            p_off = sp;
            t_off = next_st;
        } else {
            return false;
        }
    }
    while p_off < p_bytes.len() && p_bytes[p_off] == b'*' {
        p_off += 1;
    }
    p_off == p_bytes.len()
}

/// Per-file facts a query is evaluated against.
#[derive(Debug, Clone, Copy)]
pub struct FileFacts<'a> {
    pub name_lower: &'a str,
    /// Bit i set when substring i matches this file's name or a folder above it.
    pub substr_mask: u64,
    pub bytes: u64,
    /// None when the modification time is unknown.
    pub age: Option<u64>,
}

impl Query {
    pub fn matches(&self, f: &FileFacts<'_>) -> bool {
        self.terms.iter().all(|t| term_matches(t, f))
    }

    /// Bits of the query's substrings found in `name_lower`.
    pub fn substr_bits(&self, name_lower: &str) -> u64 {
        let mut m = 0u64;
        for (i, s) in self.substr.iter().enumerate().take(64) {
            if name_lower.contains(s.as_str()) {
                m |= 1 << i;
            }
        }
        m
    }

    fn needs_substr(&self) -> bool {
        !self.substr.is_empty()
    }

    fn needs_glob(&self) -> bool {
        fn has_glob(t: &Term) -> bool {
            match t {
                Term::Any(pats) => pats.iter().any(|p| matches!(p, Pattern::Glob(_))),
                Term::Not(inner) => has_glob(inner),
                Term::Size(_, _) | Term::Age(_, _) => false,
            }
        }
        self.terms.iter().any(has_glob)
    }
}

/// Writes `s` lowercased into `out` without heap allocation for ASCII names.
fn push_lower(out: &mut String, s: &str) {
    out.clear();
    if s.is_ascii() {
        out.reserve(s.len());
        for b in s.bytes() {
            out.push(b.to_ascii_lowercase() as char);
        }
    } else {
        for c in s.chars() {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
        }
    }
}

fn term_matches(t: &Term, f: &FileFacts<'_>) -> bool {
    match t {
        Term::Any(pats) => pats.iter().any(|p| match p {
            Pattern::Substr { bit, .. } => f.substr_mask & (1 << bit) != 0,
            Pattern::Glob(g) => glob_match(g, f.name_lower),
        }),
        Term::Size(Cmp::Gt, b) => f.bytes >= *b,
        Term::Size(Cmp::Lt, b) => f.bytes < *b,
        Term::Age(cmp, s) => match (cmp, f.age) {
            (_, None) => false,
            (Cmp::Gt, Some(a)) => a >= *s,
            (Cmp::Lt, Some(a)) => a < *s,
        },
        Term::Not(inner) => !term_matches(inner, f),
    }
}

/// Result of a query or clean-up idea: what lights up on the map.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    /// Per node: the node is selected, inside a selected folder, or contains a selection.
    pub lit: Vec<bool>,
    /// Per node: the node is selected or inside a selected folder.
    pub inside: Vec<bool>,
    /// Topmost selected nodes (a folder whose every file matches counts as one item).
    pub items: Vec<NodeId>,
    pub bytes_logical: u64,
    pub bytes_on_disk: u64,
}

impl Selection {
    pub fn bytes(&self, mode: SizeMode) -> u64 {
        match mode {
            SizeMode::Logical => self.bytes_logical,
            SizeMode::OnDisk => self.bytes_on_disk,
        }
    }
    pub fn is_lit(&self, id: NodeId) -> bool {
        self.lit.get(id as usize).copied().unwrap_or(false)
    }

    /// Builds a selection from explicitly chosen nodes (files or folders).
    pub fn from_nodes(tree: &SpaceTree, nodes: &[NodeId]) -> Selection {
        let mut marked = vec![false; tree.len()];
        for n in nodes {
            if tree.contains(*n) {
                marked[*n as usize] = true;
            }
        }
        finish_selection(tree, marked)
    }
}

pub(crate) fn finish_selection(tree: &SpaceTree, marked: Vec<bool>) -> Selection {
    let n = tree.len();
    let mut inside = marked.clone();
    // Parents always have smaller ids than their children.
    for i in 1..n {
        let p = tree.nodes()[i].parent;
        if p != NO_PARENT && inside[p as usize] {
            inside[i] = true;
        }
    }
    let mut lit = inside.clone();
    for i in (1..n).rev() {
        if lit[i] {
            let p = tree.nodes()[i].parent as usize;
            lit[p] = true;
        }
    }
    let mut sel = Selection {
        lit,
        inside,
        ..Default::default()
    };
    for (i, m) in marked.iter().enumerate() {
        if !*m {
            continue;
        }
        let p = tree.nodes()[i].parent;
        if p != NO_PARENT && sel.inside[p as usize] {
            continue;
        }
        let node = &tree.nodes()[i];
        sel.items.push(i as NodeId);
        sel.bytes_logical += node.size;
        sel.bytes_on_disk += node.on_disk;
    }
    sel
}

/// Evaluates `query` over every file of `tree`. Folders whose files all match collapse to one item.
pub fn select(tree: &SpaceTree, query: &Query, mode: SizeMode, now: u64) -> Selection {
    let n = tree.len();
    let live = tree.has_removed().then(|| tree.live_mask());
    let is_live = |i: usize| live.as_ref().is_none_or(|m| m[i]);

    let needs_substr = query.needs_substr();
    let needs_glob = query.needs_glob();
    let mut masks = if needs_substr {
        vec![0u64; n]
    } else {
        Vec::new()
    };
    let mut matched_files = vec![0u64; n];
    let mut file_match = vec![false; n];
    let mut lower = String::new();
    let nodes = tree.nodes();

    for (i, node) in nodes.iter().enumerate() {
        if !is_live(i) {
            continue;
        }
        let mut lowered = false;
        if needs_substr {
            let parent_mask = if i == ROOT as usize {
                0
            } else {
                masks[node.parent as usize]
            };
            let self_mask = if i == ROOT as usize {
                0
            } else {
                push_lower(&mut lower, &node.name);
                lowered = true;
                query.substr_bits(&lower)
            };
            masks[i] = parent_mask | self_mask;
        }
        if !node.is_dir {
            if needs_glob && !lowered {
                push_lower(&mut lower, &node.name);
            }
            let facts = FileFacts {
                name_lower: if needs_glob { &lower } else { "" },
                substr_mask: if needs_substr { masks[i] } else { 0 },
                bytes: node.bytes(mode),
                age: (node.modified > 0).then(|| now.saturating_sub(node.modified)),
            };
            if query.matches(&facts) {
                file_match[i] = true;
                matched_files[i] = 1;
            }
        }
    }
    for i in (1..n).rev() {
        if !is_live(i) {
            continue;
        }
        let p = nodes[i].parent as usize;
        matched_files[p] += matched_files[i];
    }
    let mut marked = file_match;
    for i in 1..n {
        if !is_live(i) {
            continue;
        }
        let node = &nodes[i];
        if node.is_dir && node.files > 0 && matched_files[i] == node.files {
            marked[i] = true;
        }
    }
    finish_selection(tree, marked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::sample;
    use crate::tree::{SpaceTreeBuilder, ROOT};

    #[test]
    fn parses_terms() {
        let q = parse("steam *.mp4|*.mkv >1GB >2y").unwrap();
        assert_eq!(q.terms.len(), 4);
        assert!(
            matches!(&q.terms[0], Term::Any(p) if p == &[Pattern::Substr { text: "steam".into(), bit: 0 }])
        );
        assert_eq!(
            q.terms[1],
            Term::Any(vec![
                Pattern::Glob("*.mp4".into()),
                Pattern::Glob("*.mkv".into())
            ])
        );
        assert_eq!(q.terms[2], Term::Size(Cmp::Gt, 1 << 30));
        assert_eq!(q.terms[3], Term::Age(Cmp::Gt, 2 * YEAR));
        assert_eq!(
            parse("<500M").unwrap().terms[0],
            Term::Size(Cmp::Lt, 500 << 20)
        );
        assert_eq!(
            parse(">6m").unwrap().terms[0],
            Term::Age(Cmp::Gt, 6 * (YEAR / 12))
        );
        assert_eq!(
            parse(">1.5g").unwrap().terms[0],
            Term::Size(Cmp::Gt, 1_610_612_736)
        );
        assert_eq!(
            parse("<30d").unwrap().terms[0],
            Term::Age(Cmp::Lt, 30 * DAY)
        );
        assert!(matches!(parse("-tmp").unwrap().terms[0], Term::Not(_)));
        assert!(parse(">abc").is_err());
        assert!(parse(">5parsecs").is_err());
        assert!(parse("").unwrap().is_empty());
    }

    #[test]
    fn globs() {
        assert!(glob_match("*.mp4", "clip.mp4"));
        assert!(!glob_match("*.mp4", "clip.mp4.part"));
        assert!(glob_match("img_????.jpg", "img_0042.jpg"));
        assert!(glob_match("*", ""));
        assert!(glob_match("a*b*c", "axxbyyc"));
        assert!(!glob_match("a*b*c", "axxbyy"));
    }

    #[test]
    fn selects_files_and_collapses_full_folders() {
        let t = sample();
        let now = 1_000_000_000;
        // Text matches a folder name: every file under Games/Steam lights, Steam collapses to 1 item.
        let s = select(&t, &parse("steam").unwrap(), SizeMode::Logical, now);
        let steam = t.find_rel("Games/Steam").unwrap();
        assert_eq!(s.items, vec![steam]);
        assert_eq!(s.bytes_logical, 950);
        assert!(s.is_lit(ROOT) && s.is_lit(t.find_rel("Games").unwrap()));
        assert!(!s.is_lit(t.find_rel("Photos").unwrap()));
        assert!(!s.is_lit(t.find_rel("Games/readme").unwrap()));
        // Size.
        let s = select(&t, &parse(">500B").unwrap(), SizeMode::Logical, now);
        assert_eq!(s.items, vec![t.find_rel("Games/Steam/big.pak").unwrap()]);
        // On-disk size changes the answer.
        let s = select(&t, &parse(">1KB").unwrap(), SizeMode::OnDisk, now);
        assert_eq!(s.items.len(), 2); // Games (all files 4096) collapses + notes.txt
                                      // Age: Photos/a.jpg is ~28 years old -> Photos collapses.
        let s = select(&t, &parse(">2y").unwrap(), SizeMode::Logical, now);
        assert_eq!(s.items, vec![t.find_rel("Photos").unwrap()]);
        // Globs and OR, negation.
        let s = select(
            &t,
            &parse("*.pak|*.jpg -small").unwrap(),
            SizeMode::Logical,
            now,
        );
        let mut names: Vec<String> = s.items.iter().map(|i| t.rel_path(*i)).collect();
        names.sort();
        assert_eq!(names, ["Games/Steam/big.pak", "Photos"]);
    }

    #[test]
    fn unknown_mtime_never_matches_age() {
        let mut b = SpaceTreeBuilder::new("/x", "x");
        b.add_file(ROOT, "nodate", 5, 5, 0);
        let t = b.finish();
        assert!(
            select(&t, &parse(">2y").unwrap(), SizeMode::Logical, 2_000_000_000)
                .items
                .is_empty()
        );
    }

    #[test]
    fn selection_from_nodes() {
        let t = sample();
        let games = t.find_rel("Games").unwrap();
        let big = t.find_rel("Games/Steam/big.pak").unwrap();
        let s = Selection::from_nodes(&t, &[games, big]);
        assert_eq!(s.items, vec![games]);
        assert_eq!(s.bytes_logical, 960);
        assert!(s.inside[big as usize]);
    }

    #[test]
    fn removed_nodes_never_match_filter_or_from_nodes() {
        let mut t = sample();
        let big = t.find_rel("Games/Steam/big.pak").unwrap();
        assert!(t.remove(big));
        let s = select(&t, &parse(">500B").unwrap(), SizeMode::Logical, 1_000_000_000);
        assert!(s.items.is_empty(), "removed big.pak must not match");
        let s2 = Selection::from_nodes(&t, &[big]);
        assert!(s2.items.is_empty(), "from_nodes must ignore removed ids");
    }
}
