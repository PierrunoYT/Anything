//! Everything-style query language and the parallel search over an [`Index`].
//!
//! Syntax (terms are ANDed, case-insensitive unless "Match case" is on):
//! - `foo bar`         names containing both `foo` and `bar`
//! - `"foo bar"`       literal text with a space; `!`, `|`, `*`, `?` and prefixes work outside
//!   the quotes (`"a b"|c`, `*"a b"*.pdf`)
//! - `!foo`            names not containing `foo`
//! - `foo|bar`         names containing `foo` or `bar`
//! - `*.rs`, `a?c`     wildcards match the whole name (`*` any text, `?` one character)
//! - `src\main`        a term with `\` (or `/`) matches against the full path
//! - `ext:rs;toml`     extension filter
//! - `file:` `folder:` entry type
//! - `size:>10mb`      size filter (`>`, `>=`, `<`, `<=`, `=`, `1mb..10mb`, `empty`)
//! - `dm:today`        modified date (`today`, `yesterday`, `24h`, `7d`, `2w`, `1y`,
//!   `2026-10-13`, `>2026-01-01`, `2026-01-01..2026-02-01`)
//! - `regex:^a.*z$`    regular expression on the name
//! - `path:foo`        force a term to match the full path

use crate::index::{Index, SortKey, VolumeIndex, compose, fold_case, thread_count};
use crate::memory::{OutOfMemory, try_filled, try_push, try_room};
use crate::util::{
    SEP, TICKS_PER_SEC, add_days, local_midnight, local_midnight_today, local_today, native_separators, now_filetime, parse_date,
};
use crossbeam_channel::{Receiver, Sender, unbounded};
use memchr::memmem;
use regex::{Regex, RegexBuilder};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, TryReserveError};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct SearchOptions {
    pub match_case: bool,
    pub match_path: bool,
    pub regex: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Sort {
    pub key: SortKey,
    pub descending: bool,
}

impl Default for Sort {
    fn default() -> Self {
        Sort { key: SortKey::Name, descending: false }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct Hit {
    pub vol: u8,
    pub idx: u32,
}

// ─── Query parsing ──────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug)]
enum Cmp {
    Lt(i64),
    Le(i64),
    Gt(i64),
    Ge(i64),
    /// Half-open range `[lo, hi)`.
    Range(i64, i64),
}

impl Cmp {
    fn matches(self, v: i64) -> bool {
        match self {
            Cmp::Lt(x) => v < x,
            Cmp::Le(x) => v <= x,
            Cmp::Gt(x) => v > x,
            Cmp::Ge(x) => v >= x,
            Cmp::Range(lo, hi) => v >= lo && v < hi,
        }
    }
}

enum Test {
    /// Boxed: a finder is several times larger than every other test.
    Text { finder: Box<memmem::Finder<'static>>, path: bool },
    /// Like `Text`, matched against the lowercased names or paths unless Match case is on. With
    /// `dotted`, `İ` stands for its lowercase form (see [`wildcard_regex`]).
    Wildcard { re: Regex, path: bool, dotted: bool },
    Regex { re: Regex, path: bool },
    /// Extensions, lowercased unless Match case is on, which compares them as written.
    Ext { exts: Vec<String> },
    Folder,
    File,
    Size(Cmp),
    Modified(Cmp),
}

/// One search term: matches when any alternative matches (`a|b`), inverted by `!`.
struct Clause {
    alts: Vec<Test>,
    /// The `file:`/`folder:` in front of the term: only entries of that type match, so `!` in
    /// front of `folder:tmp` excludes folders containing `tmp` and keeps everything else.
    kind: Option<Test>,
    negate: bool,
}

pub struct Query {
    clauses: Vec<Clause>,
    case: bool,
}

impl Query {
    pub fn parse(text: &str, opts: SearchOptions) -> Result<Query, String> {
        let case = opts.match_case;
        let mut clauses = Vec::new();

        if opts.regex {
            let text = text.trim();
            if !text.is_empty() {
                let re = RegexBuilder::new(text)
                    .case_insensitive(!case)
                    .build()
                    .map_err(|e| short_error(&e.to_string()))?;
                clauses.push(Clause { alts: vec![Test::Regex { re, path: opts.match_path }], kind: None, negate: false });
            }
            return Ok(Query { clauses, case });
        }

        for token in tokenize(text) {
            // Quoted text is literal: `!"a b"` and `folder:"my docs"` work, and `"!a"` is just text.
            let mut term = token.term();
            let negate = term.find_operator(&['!']) == Some(0);
            if negate {
                term = term.slice(1..term.text.len());
            }
            if term.text.is_empty() {
                continue;
            }
            // `folder:src` = folders whose name contains `src` (the type test is ANDed).
            let mut kind = None;
            if let Some((prefix, value)) = term.split_prefix() {
                let type_test = match prefix.as_str() {
                    "file" | "files" => Some(Test::File),
                    "folder" | "folders" | "dir" => Some(Test::Folder),
                    _ => None,
                };
                if let Some(t) = type_test {
                    if value.text.is_empty() {
                        clauses.push(Clause { alts: vec![t], kind: None, negate });
                        continue;
                    }
                    kind = Some(t);
                    term = value;
                }
            }
            let alts = parse_term(term, opts, case)?;
            if !alts.is_empty() {
                clauses.push(Clause { alts, kind, negate });
            } else if let Some(t) = kind {
                clauses.push(Clause { alts: vec![t], kind: None, negate });
            }
        }
        Ok(Query { clauses, case })
    }

    pub fn is_empty(&self) -> bool {
        self.clauses.is_empty()
    }

    /// Whether some test looks at full paths rather than names.
    fn uses_path(&self) -> bool {
        self.clauses.iter().flat_map(|c| &c.alts).any(|t| {
            matches!(t, Test::Text { path: true, .. } | Test::Wildcard { path: true, .. } | Test::Regex { path: true, .. })
        })
    }
}

fn short_error(msg: &str) -> String {
    msg.lines().rfind(|l| !l.trim().is_empty()).unwrap_or(msg).trim().to_string()
}

/// A token without its quotes, and for each byte of its text whether it was inside them.
#[derive(Default)]
struct Token {
    text: String,
    quoted: Vec<bool>,
}

impl Token {
    fn term(&self) -> Term<'_> {
        Term { text: &self.text, quoted: &self.quoted }
    }
}

/// A part of a [`Token`].
#[derive(Clone, Copy)]
struct Term<'a> {
    text: &'a str,
    quoted: &'a [bool],
}

impl<'a> Term<'a> {
    fn slice(self, range: std::ops::Range<usize>) -> Term<'a> {
        Term { text: &self.text[range.clone()], quoted: &self.quoted[range] }
    }

    /// Where the first of the characters `ops` outside quotes is.
    fn find_operator(self, ops: &[char]) -> Option<usize> {
        self.text.match_indices(ops).map(|(at, _)| at).find(|&at| !self.quoted[at])
    }

    /// Splits `prefix:value`, with the prefix in lowercase. A prefix has no quoted part.
    fn split_prefix(self) -> Option<(String, Term<'a>)> {
        let colon = self.text.find(':')?;
        let quoted = self.quoted[..=colon].contains(&true);
        (!quoted).then(|| (self.text[..colon].to_ascii_lowercase(), self.slice(colon + 1..self.text.len())))
    }

    /// The parts between the `|` outside quotes, without empty ones.
    fn alternatives(self) -> impl Iterator<Item = Term<'a>> {
        let mut rest = Some(self);
        std::iter::from_fn(move || {
            let term = rest?;
            let end = term.find_operator(&['|']);
            rest = end.map(|end| term.slice(end + 1..term.text.len()));
            Some(term.slice(0..end.unwrap_or(term.text.len())))
        })
        .filter(|term| !term.text.is_empty())
    }
}

/// Splits on whitespace, keeping `"quoted parts"` together.
fn tokenize(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut cur = Token::default();
    let mut in_quotes = false;
    for c in text.chars() {
        match c {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !cur.text.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            c => {
                cur.text.push(c);
                cur.quoted.resize(cur.text.len(), in_quotes);
            }
        }
    }
    if !cur.text.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn parse_term(term: Term, opts: SearchOptions, case: bool) -> Result<Vec<Test>, String> {
    let mut path = opts.match_path;
    let mut names = term;
    if let Some((prefix, value)) = term.split_prefix() {
        match prefix.as_str() {
            // Quotes only keep the spaces in the values of `ext:`, `size:`, `dm:` and `regex:`.
            "ext" => {
                let exts = value
                    .text
                    .split([';', ',', '|'])
                    .map(|e| e.trim().trim_start_matches('.'))
                    .filter(|e| !e.is_empty())
                    .map(|e| literal(e, case))
                    .collect();
                return Ok(vec![Test::Ext { exts }]);
            }
            "size" => return Ok(vec![Test::Size(parse_size_cmp(value.text)?)]),
            "dm" | "datemodified" | "modified" => return Ok(vec![Test::Modified(parse_date_cmp(value.text)?)]),
            "regex" => {
                let re = RegexBuilder::new(value.text)
                    .case_insensitive(!case)
                    .build()
                    .map_err(|e| short_error(&e.to_string()))?;
                return Ok(vec![Test::Regex { re, path: opts.match_path }]);
            }
            "path" => (path, names) = (true, value),
            // Drive letters like `C:` or `c:\users` are path text (see `plain_test`).
            _ => {}
        }
    }
    names.alternatives().map(|a| plain_test(a, path, case)).collect()
}

/// Text or wildcards to find in names, or in full paths when `path`, when there is a separator in
/// it or when it is a drive (`d:`). On Windows a `/` stands for `\`, quoted or not.
fn plain_test(term: Term, path: bool, case: bool) -> Result<Test, String> {
    // No name holds a `:` on Windows, and a path only the one after its drive's letter.
    let drive = cfg!(windows) && matches!(term.text.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic());
    if drive {
        let needle = if case { term.text.to_ascii_uppercase() } else { term.text.to_ascii_lowercase() };
        return Ok(Test::Text { finder: Box::new(memmem::Finder::new(needle.as_bytes()).into_owned()), path: true });
    }
    let path = path || native_separators(term.text).contains(SEP);
    if term.find_operator(&['*', '?']).is_some() {
        let dotted = !case && term.find_operator(&['?']).is_some();
        return Ok(Test::Wildcard { re: wildcard_regex(term, case, dotted)?, path, dotted });
    }
    let needle = literal(term.text, case);
    Ok(Test::Text { finder: Box::new(memmem::Finder::new(needle.as_bytes()).into_owned()), path })
}

/// Query text in the form of the names it is compared with (see [`Query::haystack`]).
fn literal(text: &str, case: bool) -> String {
    let text = native_separators(text);
    if case { compose(&text) } else { fold_case(&text) }.into_owned()
}

/// The lowercase form of `İ`, the one character whose lowercase form is two characters.
const DOTTED_I: &str = "i\u{307}";

/// The regex for a wildcard term: `*` is any text, `?` one character, the rest is literal. It
/// must match the whole name, but a `*` at either end becomes a missing anchor instead of `.*`,
/// so `*.rs` and `*abc*` run as the regex engine's fast suffix and substring searches.
/// With `dotted`, it is for text with `İ` in place of [`DOTTED_I`], so that `?` takes it whole.
fn wildcard_regex(pattern: Term, case: bool, dotted: bool) -> Result<Regex, String> {
    let mut re = String::from("(?s)");
    let mut at_start = true;
    let mut star = false;
    let mut push = |part: &str, star: &mut bool| {
        match (at_start, *star) {
            (true, false) => re.push('^'),
            (false, true) => re.push_str(".*"),
            _ => {}
        }
        re.push_str(part);
        (at_start, *star) = (false, false);
    };
    let mut rest = pattern;
    while !rest.text.is_empty() {
        let end = rest.find_operator(&['*', '?']).unwrap_or(rest.text.len());
        let next = rest.text.as_bytes().get(end);
        if end > 0 {
            let mut part = regex::escape(&literal(&rest.text[..end], case));
            if dotted {
                part = part.replace(DOTTED_I, "İ");
                // `i*` goes on finding `İ`, as it does without a `?`.
                if next == Some(&b'*') && part.ends_with('i') {
                    part.replace_range(part.len() - 1.., "[iİ]");
                }
            }
            push(&part, &mut star);
        }
        match next {
            Some(b'*') => star = true,
            Some(_) => push(".", &mut star),
            None => break,
        }
        rest = rest.slice(end + 1..rest.text.len());
    }
    if !star {
        push("$", &mut star);
    }
    Regex::new(&re).map_err(|e| short_error(&e.to_string()))
}

fn parse_size_cmp(value: &str) -> Result<Cmp, String> {
    let v = value.trim().to_ascii_lowercase();
    if v == "empty" {
        return Ok(Cmp::Le(0));
    }
    // Sizes outside 0..i64::MAX bytes are errors; nothing saturates or wraps.
    let after = |n: i64| n.checked_add(1).ok_or_else(|| "size out of range".to_string());
    // `1.1kb` is 1126.4 bytes: 1126 is less than that, and the first size that is not is 1127.
    let (down, up): (Round, Round) = (f64::floor, f64::ceil);
    if let Some((lo, hi)) = v.split_once("..") {
        return Ok(Cmp::Range(parse_bytes(lo, up)?, after(parse_bytes(hi, down)?)?));
    }
    let (ctor, round, rest): (fn(i64) -> Cmp, _, &str) = if let Some(r) = v.strip_prefix(">=") {
        (Cmp::Ge, up, r)
    } else if let Some(r) = v.strip_prefix("<=") {
        (Cmp::Le, down, r)
    } else if let Some(r) = v.strip_prefix('>') {
        (Cmp::Gt, down, r)
    } else if let Some(r) = v.strip_prefix('<') {
        (Cmp::Lt, up, r)
    } else {
        let exact = parse_bytes(v.trim_start_matches('='), down)?;
        return Ok(Cmp::Range(exact, after(exact)?));
    };
    Ok(ctor(parse_bytes(rest, round)?))
}

/// Which way a size with a fraction of a byte is made whole.
type Round = fn(f64) -> f64;

/// The bytes `s` stands for, made a whole number by `round`.
fn parse_bytes(s: &str, round: Round) -> Result<i64, String> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().map_err(|_| format!("invalid size `{s}`"))?;
    let mult: f64 = match unit.trim() {
        "" | "b" | "bytes" => 1.0,
        "k" | "kb" => 1024.0,
        "m" | "mb" => 1024.0 * 1024.0,
        "g" | "gb" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" => 1024f64.powi(4),
        u => return Err(format!("unknown size unit `{u}` (use kb, mb, gb, tb)")),
    };
    let bytes = round(n * mult);
    // `as` would saturate silently; `i64::MAX as f64` already rounds up to 2^63.
    if !bytes.is_finite() || bytes >= i64::MAX as f64 {
        return Err(format!("size `{s}` out of range"));
    }
    Ok(bytes as i64)
}

fn parse_date_cmp(value: &str) -> Result<Cmp, String> {
    let v = value.trim().to_ascii_lowercase();
    // Days are calendar days: each ends at the next date's midnight, not 24 hours after its own,
    // so a day with a daylight-saving change (23 or 25 hours) keeps its true end.
    match v.as_str() {
        // Up to the next midnight: a file dated in the future was not modified today.
        "today" => return Ok(Cmp::Range(local_midnight_today(), midnight(add_days(local_today(), 1)))),
        "yesterday" => return Ok(Cmp::Range(midnight(add_days(local_today(), -1)), local_midnight_today())),
        _ => {}
    }
    if let Some((lo, hi)) = v.split_once("..") {
        return Ok(Cmp::Range(midnight(day(lo)?), day_end(day(hi)?)));
    }
    for (prefix, ctor) in [(">=", Cmp::Ge as fn(i64) -> Cmp), ("<=", Cmp::Le), (">", Cmp::Gt), ("<", Cmp::Lt)] {
        if let Some(rest) = v.strip_prefix(prefix) {
            let date = day(rest)?;
            // `>date` means after that whole day, `<=date` includes it.
            return Ok(match prefix {
                ">" => Cmp::Ge(day_end(date)),
                "<=" => Cmp::Lt(day_end(date)),
                _ => ctor(midnight(date)),
            });
        }
    }
    if let Some(date) = parse_date(&v) {
        return Ok(Cmp::Range(midnight(date), day_end(date)));
    }
    // Relative: last N hours/days/weeks/years.
    let split = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
    let (num, unit) = v.split_at(split);
    let n: i64 = num.parse().map_err(|_| format!("invalid date `{value}` (try today, 7d or 2026-01-31)"))?;
    let secs = match unit {
        "min" | "mins" => 60,
        "h" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => 86_400,
        "w" | "week" | "weeks" => 7 * 86_400,
        "y" | "year" | "years" => 365 * 86_400,
        _ => return Err(format!("unknown date unit `{unit}` (use min, h, d, w, y)")),
    };
    let span = n
        .checked_mul(secs)
        .and_then(|s| s.checked_mul(TICKS_PER_SEC))
        .ok_or_else(|| format!("date interval `{value}` out of range"))?;
    // A span reaching back before 1601 (FILETIME zero) simply means "any date". The last N
    // hours end now: a file dated in the future is not among them.
    let now = now_filetime();
    Ok(Cmp::Range(now.saturating_sub(span).max(0), now.saturating_add(1)))
}

fn day(s: &str) -> Result<(i64, u32, u32), String> {
    parse_date(s.trim()).ok_or_else(|| format!("invalid date `{s}` (use YYYY-MM-DD)"))
}

fn midnight((y, m, d): (i64, u32, u32)) -> i64 {
    local_midnight(y, m, d)
}

/// Where a date ends: the following date's local midnight.
fn day_end(date: (i64, u32, u32)) -> i64 {
    midnight(add_days(date, 1))
}

// ─── Matching ───────────────────────────────────────────────────────────────

/// Per-thread scratch buffers so full paths are built at most once per entry.
#[derive(Default)]
struct Scratch {
    path: String,
    path_for: Option<(u32, bool)>,
    /// The folder chain of the last path built, as typed and lowercased.
    chains: [DirChain; 2],
}

impl Scratch {
    fn path<'a>(&'a mut self, v: &VolumeIndex, idx: u32, lowercase: bool) -> &'a str {
        if self.path_for != Some((idx, lowercase)) {
            let Scratch { path, path_for, chains } = self;
            path.clear();
            if idx == 0 {
                v.write_path(0, path, lowercase);
            } else {
                path.push_str(chains[lowercase as usize].folder_path(v, v.entry(idx).parent, lowercase));
                path.push(SEP);
                path.push_str(if lowercase { v.lower_name(idx) } else { v.name(idx) });
            }
            *path_for = Some((idx, lowercase));
        }
        &self.path
    }
}

/// The path of the folder whose path was built last, with the chain of folders it is made of.
/// The next folder's path reuses the part of the chain the two share, so walking the entries in
/// path order costs time linear in their number, not in their depth (FC-12). Other orders cost
/// at most what rebuilding each path from the root did.
#[derive(Default)]
struct DirChain {
    /// Folder ids from the top down, the length of `path` after each, and each id's position.
    ids: Vec<u32>,
    ends: Vec<usize>,
    position: HashMap<u32, usize>,
    /// `x:` (on Windows) followed by `\name` for each folder in `ids`.
    path: String,
    walked: Vec<u32>,
}

/// Length of the volume prefix of a path: `x:` on Windows, nothing elsewhere.
const PREFIX_LEN: usize = if cfg!(windows) { 2 } else { 0 };

impl DirChain {
    fn folder_path<'a>(&'a mut self, v: &VolumeIndex, dir: u32, lowercase: bool) -> &'a str {
        if cfg!(windows) && self.path.is_empty() {
            self.path.push(if lowercase { v.letter.to_ascii_lowercase() } else { v.letter });
            self.path.push(':');
        }
        // Climb from `dir` to the nearest folder already on the chain, or to the root.
        self.walked.clear();
        let mut cur = dir;
        let keep = loop {
            if cur == 0 || cur == crate::index::NONE || self.walked.len() > v.len() {
                break 0;
            }
            if let Some(&pos) = self.position.get(&cur) {
                break pos + 1;
            }
            self.walked.push(cur);
            cur = v.entry(cur).parent;
        };
        for id in self.ids.drain(keep..) {
            self.position.remove(&id);
        }
        self.ends.truncate(keep);
        self.path.truncate(self.ends.last().copied().unwrap_or(PREFIX_LEN));
        for &id in self.walked.iter().rev() {
            self.path.push(SEP);
            self.path.push_str(if lowercase { v.lower_name(id) } else { v.name(id) });
            self.position.insert(id, self.ids.len());
            self.ids.push(id);
            self.ends.push(self.path.len());
        }
        &self.path
    }
}

impl Query {
    fn matches(&self, v: &VolumeIndex, idx: u32, scratch: &mut Scratch) -> bool {
        self.clauses.iter().all(|c| {
            let hit = c.kind.as_ref().is_none_or(|k| self.test(k, v, idx, scratch))
                && c.alts.iter().any(|t| self.test(t, v, idx, scratch));
            hit != c.negate
        })
    }

    /// The name or full path that text, wildcards and extensions are compared with. Lowercase
    /// names are stored composed; the original ones may not be.
    fn haystack<'a>(&self, path: bool, v: &'a VolumeIndex, idx: u32, scratch: &'a mut Scratch) -> Cow<'a, str> {
        match (path, self.case) {
            (true, true) => compose(scratch.path(v, idx, false)),
            (true, false) => Cow::Borrowed(scratch.path(v, idx, true)),
            (false, true) => compose(v.name(idx)),
            (false, false) => Cow::Borrowed(v.lower_name(idx)),
        }
    }

    fn test(&self, test: &Test, v: &VolumeIndex, idx: u32, scratch: &mut Scratch) -> bool {
        match test {
            Test::Text { finder, path } => finder.find(self.haystack(*path, v, idx, scratch).as_bytes()).is_some(),
            Test::Wildcard { re, path, dotted } => {
                let text = self.haystack(*path, v, idx, scratch);
                if *dotted && text.contains(DOTTED_I) { re.is_match(&text.replace(DOTTED_I, "İ")) } else { re.is_match(&text) }
            }
            Test::Regex { re, path } => {
                if *path {
                    re.is_match(scratch.path(v, idx, false))
                } else {
                    re.is_match(v.name(idx))
                }
            }
            Test::Ext { exts } => {
                if v.entry(idx).is_dir() {
                    return false;
                }
                let name = self.haystack(false, v, idx, scratch);
                match name.rfind('.') {
                    Some(dot) if dot > 0 => exts.iter().any(|e| *e == name[dot + 1..]),
                    _ => exts.iter().any(|e| e.is_empty()),
                }
            }
            Test::Folder => v.entry(idx).is_dir(),
            Test::File => !v.entry(idx).is_dir(),
            Test::Size(cmp) => {
                let e = v.entry(idx);
                !e.is_dir() && cmp.matches(e.size.min(i64::MAX as u64) as i64)
            }
            Test::Modified(cmp) => cmp.matches(v.entry(idx).mtime),
        }
    }
}

const CANCEL_CHECK: usize = 1 << 15;

/// Below this many entries to test, a query runs on the calling thread alone.
const PARALLEL_MIN: usize = 50_000;

/// Why a search has no results to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Cancelled,
    OutOfMemory,
}

impl From<OutOfMemory> for Stop {
    fn from(_: OutOfMemory) -> Self {
        Stop::OutOfMemory
    }
}

impl From<TryReserveError> for Stop {
    fn from(_: TryReserveError) -> Self {
        Stop::OutOfMemory
    }
}

/// Keeps the entries of `order`, all from volume `vol`, that match.
fn filter_part(index: &Index, vol: usize, order: &[u32], q: &Query, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<Vec<Hit>, Stop> {
    let v = &index.volumes[vol];
    // A scratch's folder chain belongs to one volume, so each part starts a fresh one.
    let mut scratch = Scratch::default();
    let mut out = Vec::new();
    for (n, &idx) in order.iter().enumerate() {
        if n % CANCEL_CHECK == 0 && cancelled() {
            return Err(Stop::Cancelled);
        }
        if q.matches(v, idx, &mut scratch) {
            try_push(&mut out, Hit { vol: vol as u8, idx })?;
        }
    }
    Ok(out)
}

/// Filters every volume into one run of hits per volume, in `key` order. The volumes are cut into
/// parts that one set of at most [`thread_count`] threads works through, so a query starts no
/// more threads than the machine runs at once, however many drives are indexed.
fn filter_volumes(index: &Index, q: &Query, key: SortKey, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<Vec<Vec<Hit>>, Stop> {
    let volumes = &index.volumes;
    /// The `count` entries `order` lists.
    fn hits(vol: usize, count: usize, order: impl Iterator<Item = u32>) -> Result<Vec<Hit>, Stop> {
        let mut out = try_room(count)?;
        out.extend(order.map(|idx| Hit { vol: vol as u8, idx }));
        Ok(out)
    }
    if q.is_empty() {
        return volumes.iter().enumerate().map(|(vol, v)| hits(vol, v.len(), v.order(key).iter().copied())).collect();
    }
    // Paths are cheap to build in path order, where each one extends or shortens the last
    // (see `DirChain`). So a path query is filtered in path order, and its hits are then taken
    // in the requested order: linear whatever the sort, however deep the folders (FC-12).
    let by_path = q.uses_path();
    let orders: Vec<&[u32]> = volumes.iter().map(|v| if by_path { v.by_path.as_slice() } else { v.order(key) }).collect();
    let total: usize = orders.iter().map(|o| o.len()).sum();
    let threads = if total < PARALLEL_MIN { 1 } else { thread_count() };
    let part_len = total.div_ceil(threads).max(1);
    let parts: Vec<(usize, &[u32])> = orders
        .iter()
        .enumerate()
        .flat_map(|(vol, order)| order.chunks(part_len).map(move |part| (vol, part)))
        .collect();
    let workers = threads.min(parts.len());

    let found: Vec<Result<Vec<Hit>, Stop>> = if workers <= 1 {
        parts.iter().map(|&(vol, part)| filter_part(index, vol, part, q, cancelled)).collect()
    } else {
        // Each worker takes the next part until none are left.
        let next = AtomicUsize::new(0);
        let work = || {
            let mut mine = Vec::new();
            loop {
                let i = next.fetch_add(1, AtomicOrdering::Relaxed);
                let Some(&(vol, part)) = parts.get(i) else { break };
                mine.push((i, filter_part(index, vol, part, q, cancelled)));
            }
            mine
        };
        let done: Vec<Vec<_>> = std::thread::scope(|s| {
            // The threads that can be started do all the work; without any, this one does.
            let handles: Vec<_> = (0..workers).map_while(|_| std::thread::Builder::new().spawn_scoped(s, work).ok()).collect();
            if handles.is_empty() {
                return vec![work()];
            }
            // A worker's panic is a bug: pass it on, so the request is answered with an error
            // (see `Searcher::start`) rather than taken for a cancelled one.
            handles.into_iter().map(|h| h.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
        });
        let mut found = vec![Err(Stop::Cancelled); parts.len()];
        for (i, part) in done.into_iter().flatten() {
            found[i] = part;
        }
        found
    };

    let found: Vec<Vec<Hit>> = found.into_iter().collect::<Result<_, _>>()?;
    let mut sizes = vec![0; volumes.len()];
    for (&(vol, _), part) in parts.iter().zip(&found) {
        sizes[vol] += part.len();
    }
    // A volume's parts follow one another. Its first part becomes its run, and only the hits of
    // any further parts are copied.
    let mut found = parts.iter().map(|&(vol, _)| vol).zip(found).peekable();
    let mut runs: Vec<Vec<Hit>> = Vec::with_capacity(volumes.len());
    for (vol, size) in sizes.into_iter().enumerate() {
        let mut run = found.next_if(|&(v, _)| v == vol).map(|(_, part)| part).unwrap_or_default();
        run.try_reserve_exact(size - run.len())?;
        while let Some((_, part)) = found.next_if(|&(v, _)| v == vol) {
            run.extend(part);
        }
        runs.push(run);
    }
    if by_path && key != SortKey::Path {
        for (vol, (run, v)) in runs.iter_mut().zip(volumes).enumerate() {
            // A path query usually matches one drive: the others have nothing to re-sort.
            if run.is_empty() {
                continue;
            }
            let mut keep = try_filled(v.slots(), false)?;
            for hit in run.iter() {
                keep[hit.idx as usize] = true;
            }
            *run = hits(vol, run.len(), v.order(key).iter().copied().filter(|&idx| keep[idx as usize]))?;
        }
    }
    Ok(runs)
}

/// Runs a query over every volume and merges the per-volume sorted results.
pub fn search(index: &Index, q: &Query, sort: Sort, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<Vec<Hit>, Stop> {
    let runs = filter_volumes(index, q, sort.key, cancelled)?;
    let mut hits = merge(index, runs, sort.key)?;
    if sort.descending {
        hits.reverse();
    }
    Ok(hits)
}

/// Merges the volumes' runs, each in `key` order, into one list in that order.
fn merge(index: &Index, mut runs: Vec<Vec<Hit>>, key: SortKey) -> Result<Vec<Hit>, Stop> {
    runs.retain(|run| !run.is_empty());
    if runs.len() <= 1 {
        return Ok(runs.pop().unwrap_or_default());
    }
    let total: usize = runs.iter().map(Vec::len).sum();
    if key == SortKey::Path {
        // Volumes are already in drive-letter order, which is path order.
        let mut out = try_room(total)?;
        for run in runs {
            out.extend(run);
        }
        return Ok(out);
    }

    let cmp = |a: Hit, b: Hit| -> Ordering {
        let (va, vb) = (index.volume(a.vol), index.volume(b.vol));
        let ord = match key {
            SortKey::Name => va.lower_name(a.idx).cmp(vb.lower_name(b.idx)),
            SortKey::Size => va.entry(a.idx).size.cmp(&vb.entry(b.idx).size),
            SortKey::Modified => va.entry(a.idx).mtime.cmp(&vb.entry(b.idx).mtime),
            SortKey::Path => Ordering::Equal,
        };
        ord.then(a.vol.cmp(&b.vol))
    };
    let threads = if total < PARALLEL_MIN { 1 } else { thread_count() };
    merge_runs(runs, threads, &cmp)
}

/// Merges sorted runs by merging each half and then the two results, so every hit is compared
/// about log2(runs) times. While `threads` allows, the first half is merged on a thread of its
/// own, started once for that whole half: at most `threads` threads run, the caller's included.
fn merge_runs(mut runs: Vec<Vec<Hit>>, threads: usize, cmp: &(impl Fn(Hit, Hit) -> Ordering + Sync)) -> Result<Vec<Hit>, Stop> {
    if runs.len() <= 1 {
        return Ok(runs.pop().unwrap_or_default());
    }
    let second = runs.split_off(runs.len() / 2);
    let (first, second) = if threads > 1 {
        std::thread::scope(|s| {
            let first = std::thread::Builder::new().spawn_scoped(s, || merge_runs(std::mem::take(&mut runs), threads / 2, cmp));
            let second = merge_runs(second, threads - threads / 2, cmp);
            // A panic is a bug: pass it on (see `Searcher::start`).
            (first.ok().map(|first| first.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))), second)
        })
    } else {
        (None, merge_runs(second, 1, cmp))
    };
    // Without a thread of its own, the first half is merged on this one.
    let first = first.unwrap_or_else(|| merge_runs(runs, 1, cmp));
    merge_two(first?, second?, cmp)
}

fn merge_two(a: Vec<Hit>, b: Vec<Hit>, cmp: &impl Fn(Hit, Hit) -> Ordering) -> Result<Vec<Hit>, Stop> {
    let mut out = try_room(a.len() + b.len())?;
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if cmp(a[i], b[j]) != Ordering::Greater {
            out.push(a[i]);
            i += 1;
        } else {
            out.push(b[j]);
            j += 1;
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    Ok(out)
}

/// An entry remembered by what stays the same when the index updates, which moves rows and ids.
#[derive(Clone, PartialEq, Debug)]
pub struct Item {
    pub lower_name: String,
    /// The full path.
    pub path: String,
}

impl Item {
    pub fn of(index: &Index, hit: Hit) -> Item {
        let v = index.volume(hit.vol);
        Item { lower_name: v.lower_name(hit.idx).to_string(), path: v.full_path(hit.idx) }
    }
}

/// Where `item` is in `hits`, which are in `sort` order on `index`. Sorted by name, entries with
/// the same name are next to each other, so a binary search finds them without looking at every
/// hit. Other orders are scanned, but for the id a binary search in the index finds, as looking
/// up the name of every hit takes far longer.
pub fn find_row(index: &Index, hits: &[Hit], sort: Sort, item: &Item) -> Option<usize> {
    let Item { lower_name, path } = item;
    let name_of = |h: &Hit| index.volume(h.vol).lower_name(h.idx);
    let is_it = |h: &Hit| name_of(h) == lower_name && index.volume(h.vol).full_path(h.idx) == *path;
    if sort.key != SortKey::Name {
        let hit = index.volumes.iter().enumerate().find_map(|(vol, v)| {
            let order = v.order(SortKey::Name);
            let start = order.partition_point(|&idx| v.lower_name(idx) < lower_name.as_str());
            order[start..]
                .iter()
                .map(|&idx| Hit { vol: vol as u8, idx })
                .take_while(|h| name_of(h) == lower_name)
                .find(is_it)
        })?;
        return hits.iter().position(|h| *h == hit);
    }
    let start = hits.partition_point(|h| if sort.descending { name_of(h) > lower_name.as_str() } else { name_of(h) < lower_name.as_str() });
    hits[start..]
        .iter()
        .take_while(|h| name_of(h) == lower_name)
        .position(is_it)
        .map(|row| start + row)
}

// ─── Background searcher ────────────────────────────────────────────────────

pub struct Request {
    pub generation: u64,
    pub index: Index,
    pub text: String,
    pub options: SearchOptions,
    pub sort: Sort,
    /// The selected item, to find in the results.
    pub select: Option<Item>,
}

/// What the search thread does.
enum Job {
    Search(Request),
    /// Finds another item in results it has already sent.
    Find(Response),
}

pub struct Response {
    pub generation: u64,
    /// The snapshot the hits refer to.
    pub index: Index,
    pub hits: Arc<Vec<Hit>>,
    /// The order the hits are in.
    pub sort: Sort,
    /// The item the request asked to find, and its row, if the hits have it.
    pub select: Option<Item>,
    pub row: Option<usize>,
    /// What the searcher's ranker picked from the hits; empty without a ranker.
    pub top: Vec<Hit>,
    pub error: Option<String>,
    pub elapsed: Duration,
}

impl Response {
    fn find_selected(&mut self) {
        self.row = self.select.as_ref().and_then(|item| find_row(&self.index, &self.hits, self.sort, item));
    }
}

/// Picks the hits worth showing, given the snapshot, the hits and the query text.
pub type Ranker = Box<dyn Fn(&Index, &[Hit], &str) -> Vec<Hit> + Send>;

/// Unfiltered result lists for the snapshot they were computed on, for the last
/// [`EverythingCache::KEEP`] sort orders used. The snapshot's volumes are referenced weakly,
/// not by address: a weak reference keeps the allocation from being reused by a newer volume,
/// which would then be served the old results (MIN-04), without keeping the index itself alive.
/// A strong one kept a whole replaced index in memory for as long as the quick bar stayed closed.
#[derive(Default)]
struct EverythingCache {
    snapshot: Vec<std::sync::Weak<VolumeIndex>>,
    /// Least recently used first.
    lists: Vec<(Sort, Arc<Vec<Hit>>)>,
}

impl EverythingCache {
    /// Each list holds every entry (40 MB for 5 million), so only the latest few sorts are kept:
    /// enough to flip a column between ascending and descending.
    const KEEP: usize = 2;

    /// Forgets the cached lists unless `volumes` is the snapshot they belong to.
    fn use_snapshot(&mut self, volumes: &[Arc<VolumeIndex>]) {
        let same = self.snapshot.len() == volumes.len()
            && self.snapshot.iter().zip(volumes).all(|(a, b)| std::ptr::eq(a.as_ptr(), Arc::as_ptr(b)));
        if !same {
            self.snapshot = volumes.iter().map(Arc::downgrade).collect();
            self.lists.clear();
        }
    }

    fn get(&mut self, sort: Sort) -> Option<Arc<Vec<Hit>>> {
        let pos = self.lists.iter().position(|(s, _)| *s == sort)?;
        let entry = self.lists.remove(pos);
        let hits = Arc::clone(&entry.1);
        self.lists.push(entry);
        Some(hits)
    }

    /// [`search`], and once more without the cached lists when the memory runs out.
    fn search(&mut self, index: &Index, q: &Query, sort: Sort, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<Vec<Hit>, Stop> {
        let result = search(index, q, sort, cancelled);
        if self.lists.is_empty() || !matches!(result, Err(Stop::OutOfMemory)) {
            return result;
        }
        self.lists.clear();
        search(index, q, sort, cancelled)
    }

    fn insert(&mut self, sort: Sort, hits: Arc<Vec<Hit>>) {
        if self.lists.len() >= Self::KEEP {
            self.lists.remove(0);
        }
        self.lists.push((sort, hits));
    }
}

/// Runs searches on a background thread; newer requests cancel older ones.
pub struct Searcher {
    tx: Sender<Job>,
    pub results: Receiver<Response>,
    /// Answers requests the search thread can no longer take.
    failed: Sender<Response>,
    latest: Arc<AtomicU64>,
    next_generation: u64,
}

impl Searcher {
    pub fn new(on_result: impl Fn() + Send + 'static) -> Self {
        Self::start(on_result, None)
    }

    /// A searcher that also ranks each result on its own thread, so ranking a long list of hits
    /// never holds up the UI.
    pub fn with_ranker(on_result: impl Fn() + Send + 'static, ranker: Ranker) -> Self {
        Self::start(on_result, Some(ranker))
    }

    fn start(on_result: impl Fn() + Send + 'static, ranker: Option<Ranker>) -> Self {
        let (tx, rx) = unbounded::<Job>();
        let (res_tx, res_rx) = unbounded::<Response>();
        let res_tx_failed = res_tx.clone();
        let latest = Arc::new(AtomicU64::new(0));
        let latest_bg = Arc::clone(&latest);

        std::thread::Builder::new()
            .name("search".into())
            .spawn(move || {
                // Unfiltered result lists are large and expensive to merge; reuse them while the
                // snapshot is unchanged (e.g. when the query is cleared again).
                let mut everything = EverythingCache::default();
                while let Ok(mut job) = rx.recv() {
                    while let Ok(newer) = rx.try_recv() {
                        job = newer;
                    }
                    let req = match job {
                        Job::Search(req) => req,
                        Job::Find(mut response) => {
                            response.find_selected();
                            if res_tx.send(response).is_err() {
                                break;
                            }
                            on_result();
                            continue;
                        }
                    };
                    let start = Instant::now();
                    let generation = req.generation;
                    let cancelled = || latest_bg.load(AtomicOrdering::Relaxed) != generation;
                    // A panic here (a bug, in the search or the ranker) answers this request with
                    // an error instead of leaving the caller waiting, and the thread goes on: the
                    // cache only changes once a search has finished, so nothing is left half done.
                    let answer = std::panic::catch_unwind(AssertUnwindSafe(|| {
                        everything.use_snapshot(&req.index.volumes);
                        let (hits, error) = match Query::parse(&req.text, req.options) {
                            Ok(q) if q.is_empty() => match everything.get(req.sort) {
                                Some(hits) => (hits, None),
                                None => {
                                    let h = Arc::new(everything.search(&req.index, &q, req.sort, &cancelled)?);
                                    everything.insert(req.sort, Arc::clone(&h));
                                    (h, None)
                                }
                            },
                            Ok(q) => (Arc::new(everything.search(&req.index, &q, req.sort, &cancelled)?), None),
                            Err(e) => (Arc::new(Vec::new()), Some(e)),
                        };
                        if cancelled() {
                            return Err(Stop::Cancelled);
                        }
                        let top = ranker.as_ref().map_or_else(Vec::new, |rank| rank(&req.index, &hits, &req.text));
                        Ok((hits, top, error))
                    }));
                    let failed = |why: &str| (Arc::new(Vec::new()), Vec::new(), Some(why.to_string()));
                    let (hits, top, error) = match answer {
                        Ok(Ok(answer)) => answer,
                        Ok(Err(Stop::Cancelled)) => continue,
                        Ok(Err(Stop::OutOfMemory)) => failed("Not enough memory for the results of this search."),
                        Err(_) => failed("This search failed (an internal error)."),
                    };
                    let mut response = Response {
                        generation,
                        index: req.index,
                        hits,
                        sort: req.sort,
                        select: req.select,
                        row: None,
                        top,
                        error,
                        elapsed: start.elapsed(),
                    };
                    response.find_selected();
                    if res_tx.send(response).is_err() {
                        break;
                    }
                    on_result();
                }
            })
            .expect("spawn search thread");

        Searcher { tx, results: res_rx, failed: res_tx_failed, latest, next_generation: 0 }
    }

    pub fn submit(&mut self, index: Index, text: &str, options: SearchOptions, sort: Sort) -> u64 {
        self.submit_selecting(index, text, options, sort, None)
    }

    /// Like [`Searcher::submit`], and also finds the row `select` has in the results: the list can
    /// be too long to look through on the UI thread.
    pub fn submit_selecting(&mut self, index: Index, text: &str, options: SearchOptions, sort: Sort, select: Option<Item>) -> u64 {
        let generation = self.next_generation();
        self.send(generation, sort, Job::Search(Request { generation, index, text: text.to_string(), options, sort, select }));
        generation
    }

    /// Asks for the same results again with the row of another item, for a selection that changed
    /// while the search ran.
    pub fn find_again(&mut self, results: Response, select: Item) -> u64 {
        let generation = self.next_generation();
        self.send(generation, results.sort, Job::Find(Response { generation, select: Some(select), ..results }));
        generation
    }

    /// The number of a new request, which cancels the ones before it.
    fn next_generation(&mut self) -> u64 {
        self.next_generation += 1;
        self.latest.store(self.next_generation, AtomicOrdering::Relaxed);
        self.next_generation
    }

    fn send(&self, generation: u64, sort: Sort, job: Job) {
        if let Err(unsent) = self.tx.send(job) {
            // The search thread is gone (it panicked): answer with an error rather than leave
            // the caller waiting for a result that never comes.
            let index = match unsent.into_inner() {
                Job::Search(request) => request.index,
                Job::Find(response) => response.index,
            };
            let _ = self.failed.send(Response {
                generation,
                index,
                hits: Arc::new(Vec::new()),
                sort,
                select: None,
                row: None,
                top: Vec::new(),
                error: Some("Searching stopped working. Restart Anything.".into()),
                elapsed: Duration::ZERO,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::tests::sample;
    use crate::index::{ATTR_DIRECTORY, Source, VolumeBuilder};
    use crate::util::native;

    #[test]
    fn a_ranker_runs_on_the_search_thread() {
        let test_thread = std::thread::current().id();
        let ranker: Ranker = Box::new(move |_, hits, text| {
            assert_ne!(std::thread::current().id(), test_thread);
            assert_eq!(text, "main");
            hits.to_vec()
        });
        let mut searcher = Searcher::with_ranker(|| {}, ranker);
        let index = Index::default().with_volume(Arc::new(sample()));
        let generation = searcher.submit(index, "main", SearchOptions::default(), Sort::default());
        let res = searcher.results.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(res.generation, generation);
        assert_eq!(res.hits.len(), 1);
        assert_eq!(res.top, *res.hits);
    }

    /// Running out of memory for a list of results ended the process. Each large allocation is
    /// refused in turn: the search says so, and works again without the lists kept for later.
    #[test]
    fn running_out_of_memory_while_searching_is_an_error() {
        use crate::index::tests::refusing;
        let volume = |letter| {
            let mut b = VolumeBuilder::new(letter);
            let dir = b.push("dir", 0, ATTR_DIRECTORY, 0, 1);
            for i in 0..20_000 {
                b.push(&format!("f{i}"), dir, 0, i, 1);
            }
            Arc::new(b.finish(Source::Walk, Duration::ZERO).unwrap())
        };
        let index = Index::default().with_volume(volume('C')).with_volume(volume('D'));
        let by_path = native(r"dir\f");
        for (text, key, expected) in
            [("", SortKey::Name, 40_002), ("", SortKey::Path, 40_002), ("f", SortKey::Size, 40_000), (&by_path, SortKey::Size, 40_000)]
        {
            let q = Query::parse(text, SearchOptions::default()).unwrap();
            let sort = Sort { key, descending: false };
            let mut failed = 0;
            loop {
                let (result, refused) = refusing(failed + 1, || search(&index, &q, sort, &|| false));
                if !refused {
                    assert_eq!(result.unwrap().len(), expected);
                    break;
                }
                assert_eq!(result, Err(Stop::OutOfMemory));
                failed += 1;
            }
            assert!(failed >= 3, "only {failed} allocations were refused for `{text}`");

            let mut cache = EverythingCache::default();
            cache.insert(sort, Arc::default());
            let (result, refused) = refusing(1, || cache.search(&index, &q, sort, &|| false));
            assert!(refused && cache.lists.is_empty());
            assert_eq!(result.unwrap().len(), expected);
        }
    }

    #[test]
    fn without_a_ranker_nothing_is_ranked() {
        let mut searcher = Searcher::new(|| {});
        let index = Index::default().with_volume(Arc::new(sample()));
        searcher.submit(index, "main", SearchOptions::default(), Sort::default());
        let res = searcher.results.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(res.hits.len(), 1);
        assert!(res.top.is_empty());
    }

    /// A panic while answering a request (a filter worker's used to be taken for a cancelled
    /// search) left the caller showing a spinner forever. Now that request gets an error, and
    /// later ones are answered as usual.
    #[test]
    fn a_panicking_search_is_answered_with_an_error() {
        let ranker: Ranker = Box::new(|_, hits, text| {
            assert_ne!(text, "main", "ranker failed (expected by this test)");
            hits.to_vec()
        });
        let mut searcher = Searcher::with_ranker(|| {}, ranker);
        let index = Index::default().with_volume(Arc::new(sample()));
        let failed = searcher.submit(index.clone(), "main", SearchOptions::default(), Sort::default());
        let res = searcher.results.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(res.generation, failed);
        assert!(res.error.is_some());
        assert!(res.hits.is_empty());
        let generation = searcher.submit(index, "big", SearchOptions::default(), Sort::default());
        let res = searcher.results.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(res.generation, generation);
        assert_eq!((res.error, res.hits.len()), (None, 1));
    }

    /// Once the search thread has died, a request used to vanish: the caller showed a spinner
    /// forever. Now it gets an error response for that generation.
    #[test]
    fn requests_to_a_dead_search_thread_get_an_error() {
        let mut searcher = Searcher::new(|| panic!("result callback failed (expected by this test)"));
        let index = Index::default().with_volume(Arc::new(sample()));
        // The callback after the first result kills the thread; a later request finds it gone.
        let first = searcher.submit(index.clone(), "main", SearchOptions::default(), Sort::default());
        assert_eq!(searcher.results.recv_timeout(Duration::from_secs(10)).unwrap().generation, first);
        let deadline = Instant::now() + Duration::from_secs(10);
        let res = loop {
            assert!(Instant::now() < deadline, "no error response");
            let generation = searcher.submit(index.clone(), "main", SearchOptions::default(), Sort::default());
            if let Ok(res) = searcher.results.recv_timeout(Duration::from_millis(50)) {
                assert_eq!(res.generation, generation);
                break res;
            }
        };
        assert!(res.error.is_some());
        assert!(res.hits.is_empty());
    }

    /// A chain of `depth` folders with one file in each, names varying so name order is mixed.
    fn chain(depth: u32) -> VolumeIndex {
        let mut b = VolumeBuilder::new('C');
        let mut parent = 0;
        for i in 0..depth {
            let dir = b.push(&format!("d{}", (i * 7919) % depth), parent, ATTR_DIRECTORY, 0, 0);
            b.push(&format!("f{i}"), dir, 0, 1, 0);
            parent = dir;
        }
        b.finish(Source::Walk, Duration::ZERO).unwrap()
    }

    /// FC-12: incrementally built paths equal `full_path` in every order, both cases.
    #[test]
    fn scratch_paths_match_full_paths() {
        for v in [chain(60), sample()] {
            for key in [SortKey::Name, SortKey::Path, SortKey::Size, SortKey::Modified] {
                let mut scratch = Scratch::default();
                for &idx in v.order(key).iter().chain(&[0]) {
                    assert_eq!(scratch.path(&v, idx, false), v.full_path(idx));
                    assert_eq!(scratch.path(&v, idx, true), v.full_path(idx).to_lowercase());
                }
            }
        }
    }

    /// FC-12: a path query over a 20,000-level chain rebuilt every entry's path from the root,
    /// O(depth²) per keystroke whatever the sort. It is now linear.
    #[test]
    fn path_queries_on_deep_chains_are_linear() {
        let index = Index::default().with_volume(Arc::new(chain(20_000)));
        for (text, key) in [("path:zzz", SortKey::Name), ("path:zzz", SortKey::Path), ("\\d1\\ f1*", SortKey::Size)] {
            let q = Query::parse(text, SearchOptions::default()).unwrap();
            let start = Instant::now();
            search(&index, &q, Sort { key, descending: false }, &|| false).unwrap();
            let took = start.elapsed();
            // About 2 s each before (optimised test profile). Now about 85 ms for `path:` and
            // 210 ms for the glob on a fast machine, and 2–3× that on CI runners.
            assert!(took < Duration::from_millis(1500), "`{text}` by {key:?} took {took:?}");
        }
    }

    /// Large queries over several drives are cut into parts shared by one set of threads. The
    /// parts must come back together in each drive's order, path queries included, and a
    /// cancelled query must give no result. Merged (on threads too), the hits keep each drive's
    /// order and are in key order across drives.
    #[test]
    fn parallel_filtering_keeps_each_volumes_order() {
        let mut index = Index::default();
        for letter in ['C', 'D', 'E'] {
            let mut b = VolumeBuilder::new(letter);
            for i in 0..20_000u32 {
                let dir = b.push(&format!("d{}", (i * 7919) % 20_000), 0, ATTR_DIRECTORY, 0, i64::from(i));
                b.push(&format!("f{i}.txt"), dir, 0, u64::from(i % 97), i64::from(i % 13));
                b.push(&format!("g{i}.rs"), dir, 0, u64::from(i % 89), i64::from(i % 7));
            }
            index = index.with_volume(Arc::new(b.finish(Source::Walk, Duration::ZERO).unwrap()));
        }
        assert!(index.volumes.iter().map(|v| v.len()).sum::<usize>() >= PARALLEL_MIN);
        for text in ["1", "!7 ext:rs", "\\d12", "path:3\\f"].map(native) {
            let q = Query::parse(&text, SearchOptions::default()).unwrap();
            for key in [SortKey::Name, SortKey::Path, SortKey::Size, SortKey::Modified] {
                let expected: Vec<Vec<Hit>> = index
                    .volumes
                    .iter()
                    .enumerate()
                    .map(|(vol, v)| {
                        let mut scratch = Scratch::default();
                        let matches = v.order(key).iter().copied().filter(|&idx| q.matches(v, idx, &mut scratch));
                        matches.map(|idx| Hit { vol: vol as u8, idx }).collect()
                    })
                    .collect();
                assert!(expected.iter().all(|l| !l.is_empty()), "`{text}` matches on every drive");
                assert_eq!(filter_volumes(&index, &q, key, &|| false).unwrap(), expected, "`{text}` by {key:?}");
                assert_eq!(filter_volumes(&index, &q, key, &|| true), Err(Stop::Cancelled), "`{text}` cancelled");

                let hits = search(&index, &q, Sort { key, descending: false }, &|| false).unwrap();
                assert_eq!(hits.len(), expected.iter().map(Vec::len).sum::<usize>());
                for (vol, run) in expected.iter().enumerate() {
                    let mine: Vec<Hit> = hits.iter().copied().filter(|h| h.vol as usize == vol).collect();
                    assert_eq!(&mine, run, "`{text}` by {key:?}");
                }
                let in_order = |a: Hit, b: Hit| {
                    let (va, vb) = (index.volume(a.vol), index.volume(b.vol));
                    match key {
                        SortKey::Name => (va.lower_name(a.idx), a.vol) <= (vb.lower_name(b.idx), b.vol),
                        SortKey::Size => (va.entry(a.idx).size, a.vol) <= (vb.entry(b.idx).size, b.vol),
                        SortKey::Modified => (va.entry(a.idx).mtime, a.vol) <= (vb.entry(b.idx).mtime, b.vol),
                        SortKey::Path => a.vol <= b.vol,
                    }
                };
                assert!(hits.windows(2).all(|w| in_order(w[0], w[1])), "`{text}` by {key:?} merged out of order");
            }
        }
    }

    /// MIN-04: the cache keeps its snapshot's allocation (so its address cannot be reused by a
    /// newer one) and drops the cached lists when a different snapshot arrives. It does not keep
    /// the index itself: a replaced index stayed in memory while the quick bar was closed.
    #[test]
    fn unfiltered_cache_tracks_its_snapshot_without_keeping_it() {
        let old = Arc::new(sample());
        let mut cache = EverythingCache::default();
        cache.use_snapshot(std::slice::from_ref(&old));
        cache.insert(Sort::default(), Arc::new(Vec::new()));
        assert_eq!(Arc::strong_count(&old), 1, "the cache must not keep the index alive");
        assert_eq!(Arc::weak_count(&old), 1, "but must keep its allocation");
        cache.use_snapshot(std::slice::from_ref(&old));
        assert!(cache.get(Sort::default()).is_some());

        drop(old);
        let new = Arc::new(sample());
        cache.use_snapshot(std::slice::from_ref(&new));
        assert!(cache.get(Sort::default()).is_none());
    }

    /// The cache kept one full list per sort order it had seen (up to eight), hundreds of MB on
    /// a large index. It now keeps the most recently used two.
    #[test]
    fn unfiltered_cache_keeps_the_latest_two_sorts() {
        let sort = |key, descending| Sort { key, descending };
        let (name, name_desc, size) = (sort(SortKey::Name, false), sort(SortKey::Name, true), sort(SortKey::Size, false));
        let mut cache = EverythingCache::default();
        cache.use_snapshot(&[Arc::new(sample())]);
        cache.insert(name, Arc::new(Vec::new()));
        cache.insert(name_desc, Arc::new(Vec::new()));
        assert!(cache.get(name).is_some(), "using a list keeps it");
        cache.insert(size, Arc::new(Vec::new()));
        assert!(cache.get(name_desc).is_none(), "the least recently used list is dropped");
        assert!(cache.get(name).is_some());
        assert!(cache.get(size).is_some());
    }

    fn run(text: &str, opts: SearchOptions, sort: Sort) -> Result<Vec<String>, String> {
        let index = Index::default().with_volume(Arc::new(sample()));
        let q = Query::parse(text, opts)?;
        let hits = search(&index, &q, sort, &|| false).unwrap();
        Ok(hits.iter().map(|h| index.volume(h.vol).name(h.idx).to_string()).collect())
    }

    fn names(text: &str) -> Vec<String> {
        run(text, SearchOptions::default(), Sort::default()).unwrap()
    }

    #[test]
    fn text_terms_negation_and_or() {
        assert_eq!(names(""), ["big.bin", "docs", "main.rs", "Notes.TXT", "readme.md", "src"]);
        assert_eq!(names("NOTES"), ["Notes.TXT"]);
        assert_eq!(names("e m"), ["readme.md"]);
        assert_eq!(names("!s"), ["big.bin", "readme.md"]);
        assert_eq!(names("main|big"), ["big.bin", "main.rs"]);
        assert_eq!(names("\"me.m\""), ["readme.md"]);
    }

    /// MIN-04: `!` and the `file:`/`folder:`/`ext:`/`path:`… prefixes apply to a quoted phrase
    /// written after them. They used to be searched for as text (`!"me.m"` looked for `!me.m`).
    /// Inside the quotes everything stays literal.
    #[test]
    fn prefixes_apply_to_quoted_phrases() {
        assert_eq!(names("!\"me.m\""), ["big.bin", "docs", "main.rs", "Notes.TXT", "src"]);
        assert_eq!(names("folder:\"oc\""), ["docs"]);
        assert_eq!(names("file:\"m\""), ["main.rs", "readme.md"]);
        assert_eq!(names("!folder:\"o\""), names("!folder:o"));
        assert_eq!(names("!\"m\" file:"), names("!m file:"));
        assert_eq!(names("ext:\"md\""), ["readme.md"]);
        assert_eq!(names(&native("path:\"docs\\\"")), ["Notes.TXT", "readme.md"]);
        // Quoted, the same characters are text: no negation, no prefix, no wildcard.
        assert_eq!(names("\"!me\""), Vec::<String>::new());
        assert_eq!(names("\"folder:oc\""), Vec::<String>::new());
        assert_eq!(names("\"*.rs\""), Vec::<String>::new());
    }

    /// A quoted `/` is a path separator like an unquoted one: `"src/main"` found nothing because
    /// only unquoted terms had their `/` turned into `\`.
    #[test]
    fn quoted_terms_match_paths_with_slashes() {
        assert_eq!(names("\"src/main\""), ["main.rs"]);
        assert_eq!(names(&format!("\"{}\"", native("c:/src/"))), names(&native("c:/src/")));
        assert_eq!(names("!\"docs/\""), names(&native("!docs\\")));
    }

    #[test]
    fn match_case_option() {
        let opts = SearchOptions { match_case: true, ..Default::default() };
        assert_eq!(run("notes", opts, Sort::default()).unwrap(), Vec::<String>::new());
        assert_eq!(run("Notes", opts, Sort::default()).unwrap(), ["Notes.TXT"]);
    }

    #[test]
    fn wildcards_paths_and_prefixes() {
        assert_eq!(names("*.rs"), ["main.rs"]);
        assert_eq!(names("*.r"), Vec::<String>::new());
        assert_eq!(names(&native("docs\\")), ["Notes.TXT", "readme.md"]);
        assert_eq!(names(&native("c:/src/")), ["main.rs"]);
        assert_eq!(names("ext:md;txt"), ["Notes.TXT", "readme.md"]);
        assert_eq!(names("folder:"), ["docs", "src"]);
        assert_eq!(names("file: m"), ["main.rs", "readme.md"]);
        assert_eq!(names("folder:s"), ["docs", "src"]);
        assert_eq!(names("folder:oc"), ["docs"]);
        assert_eq!(names("!folder:"), names("file:"));
        assert_eq!(names("size:>200"), ["big.bin", "main.rs"]);
        assert_eq!(names("size:50..100"), ["Notes.TXT", "readme.md"]);
        assert_eq!(names("regex:^[a-m].*\\.\\w+$"), ["big.bin", "main.rs"]);
        assert!(Query::parse("size:>10zb", SearchOptions::default()).is_err());
        assert!(Query::parse("regex:(", SearchOptions::default()).is_err());
    }

    /// `d:` was looked for in the names, none of which can hold a `:`, so it found nothing.
    #[cfg(windows)]
    #[test]
    fn a_drive_letter_finds_what_is_on_the_drive() {
        assert_eq!(names("c:"), names(""));
        assert_eq!(names("C: main"), ["main.rs"]);
        assert_eq!(names("c:|d: file:"), names("file:"));
        assert_eq!(names("d:"), Vec::<String>::new());
        assert_eq!(names("!c:"), Vec::<String>::new());
        let case = SearchOptions { match_case: true, ..Default::default() };
        assert_eq!(run("c:", case, Sort::default()).unwrap(), names(""));
    }

    /// Which of `files`, in the drive's root, `text` finds, in the order given.
    fn found<'a>(files: &[&'a str], text: &str, opts: SearchOptions) -> Vec<&'a str> {
        let mut b = VolumeBuilder::new('C');
        for name in files {
            b.push(name, 0, 0, 1, 1);
        }
        let index = Index::default().with_volume(Arc::new(b.finish(Source::Walk, Duration::ZERO).unwrap()));
        let q = Query::parse(text, opts).unwrap();
        let hits = search(&index, &q, Sort::default(), &|| false).unwrap();
        let hits: Vec<&str> = hits.iter().map(|h| index.volume(h.vol).name(h.idx)).collect();
        files.iter().copied().filter(|name| hits.contains(name)).collect()
    }

    /// Wildcards used to compare bytes: `?` missed `é`, and letters outside ASCII matched only
    /// in the case typed.
    #[test]
    fn wildcards_match_characters_in_any_case() {
        let files = ["ÜBUNG.txt", "aéc", "ü.txt", "İ.txt", "abc", "xabcx"];
        let any = |text| found(&files, text, SearchOptions::default());
        assert_eq!(any("*übung*"), ["ÜBUNG.txt"]);
        assert_eq!(any("a?c"), ["aéc", "abc"]);
        assert_eq!(any("?.txt"), ["ü.txt", "İ.txt"]);
        assert_eq!(any("*B?"), ["abc"]);
        assert_eq!(any("?b*"), ["ÜBUNG.txt", "abc"]);
        assert_eq!(any("**?b**x"), ["xabcx"]);
        assert_eq!(any("*"), files);
        assert_eq!(any("path:*\\a?c".replace('\\', std::path::MAIN_SEPARATOR_STR).as_str()), ["aéc", "abc"]);
        let case = SearchOptions { match_case: true, ..Default::default() };
        assert_eq!(found(&files, "*übung*", case), Vec::<&str>::new());
        assert_eq!(found(&files, "*ÜBUNG*", case), ["ÜBUNG.txt"]);
        assert_eq!(found(&files, "?.txt", case), ["ü.txt", "İ.txt"]);
    }

    /// Lowercase `İ` is two characters, and `??` took them for two.
    #[test]
    fn a_dotted_capital_i_is_one_character() {
        let files = ["İ.txt", "ab.txt", "İx.txt", "ix.txt"];
        let any = |text| found(&files, text, SearchOptions::default());
        assert_eq!(any("??.txt"), ["ab.txt", "İx.txt", "ix.txt"]);
        assert_eq!(any("?x.txt"), ["İx.txt", "ix.txt"]);
        assert_eq!(any("i?.txt"), ["ix.txt"]);
        assert_eq!(any("İ?.txt"), ["İx.txt"]);
        assert_eq!(any("i*.tx?"), ["İ.txt", "İx.txt", "ix.txt"]);
        assert_eq!(any("i*.txt"), ["İ.txt", "İx.txt", "ix.txt"]);
    }

    /// Lowercase `Σ` is `ς` at the end of a word and `σ` elsewhere. Names and queries were
    /// lowercased with that rule, so `ΟΔΟΣ` missed `ΟΔΟΣ.txt` (`οδοσ.txt`, as `.` is followed by
    /// a letter), and `ΣΥΜΒΑΣ` missed `ΣΥΜΒΑΣΗ`.
    #[test]
    fn greek_sigmas_are_one_letter() {
        let files = ["ΟΔΟΣ.txt", "οδος", "ΣΥΜΒΑΣΗ.pdf", "a.ΟΔΟΣ"];
        let any = |text| found(&files, text, SearchOptions::default());
        for text in ["ΟΔΟΣ", "οδος", "οδοσ", "\"οδος\"", "*οδος*"] {
            assert_eq!(any(text), ["ΟΔΟΣ.txt", "οδος", "a.ΟΔΟΣ"], "{text}");
        }
        assert_eq!(any("ΣΥΜΒΑΣ"), ["ΣΥΜΒΑΣΗ.pdf"]);
        assert_eq!(any("*ΟΔΟΣ"), ["οδος", "a.ΟΔΟΣ"]);
        assert_eq!(any("ext:οδος"), ["a.ΟΔΟΣ"]);
        let case = SearchOptions { match_case: true, ..Default::default() };
        assert_eq!(found(&files, "οδος", case), ["οδος"]);
    }

    /// A name made on a Mac can hold `ü` as `u` and a combining `¨`, which the typed `ü` missed.
    /// The name shown and the path opened stay as they are on the disk.
    #[test]
    fn decomposed_names_match_composed_text_and_back() {
        let files = ["U\u{308}bung.a\u{308}x", "übung 2.txt", "ubung.txt"];
        let any = |text| found(&files, text, SearchOptions::default());
        for text in ["übung", "ÜBUNG", "u\u{308}bung", "\"übung\"", "?bung* !ubung", "path:übung"] {
            assert_eq!(any(text), files[..2], "{text}");
        }
        assert_eq!(any("ext:äx"), files[..1]);
        let case = SearchOptions { match_case: true, ..Default::default() };
        for text in ["Übung", "U\u{308}bung", "?bung.*x", "path:Übung", "ext:äx"] {
            assert_eq!(found(&files, text, case), files[..1], "{text}");
        }

        let mut b = VolumeBuilder::new('C');
        let dir = b.push("u\u{308}", 0, ATTR_DIRECTORY, 0, 0);
        let file = b.push("e\u{301}.txt", dir, 0, 1, 1);
        let index = Index::default().with_volume(Arc::new(b.finish(Source::Walk, Duration::ZERO).unwrap()));
        let q = Query::parse("ü/é", SearchOptions::default()).unwrap();
        let hits = search(&index, &q, Sort::default(), &|| false).unwrap();
        assert_eq!(hits, [Hit { vol: 0, idx: file }]);
        let full = native("C:\\u\u{308}\\e\u{301}.txt");
        assert_eq!(index.volume(0).full_path(file), full);
        assert_eq!(find_row(&index, &hits, Sort::default(), &Item::of(&index, hits[0])), Some(0));
    }

    /// Quotes make only the text inside them literal. One quoted part used to make a whole term
    /// literal (`"foo bar"|x` looked for that text), except after `path:`, where the quotes did
    /// nothing at all.
    #[test]
    fn only_text_inside_quotes_is_literal() {
        let files = ["foo bar.txt", "baz qux.md", "my report v2.pdf", "my report.txt", "what!.txt", "ab.txt"];
        let any = |text| found(&files, text, SearchOptions::default());
        assert_eq!(any("\"foo bar\"|\"baz qux\""), ["foo bar.txt", "baz qux.md"]);
        assert_eq!(any("!\"foo bar\"|\"baz qux\"|.pdf"), ["my report.txt", "what!.txt", "ab.txt"]);
        assert_eq!(any("*\"my report\"*.pdf"), ["my report v2.pdf"]);
        assert_eq!(any("\"my report\"?txt"), ["my report.txt"]);
        assert_eq!(any("path:*\"foo bar\"*"), ["foo bar.txt"]);
        assert_eq!(any("fo\"o b\"ar"), ["foo bar.txt"]);
        for quoted in ["path:\"what?\"", "path:\"a|b\"", "path:\"*\"", "*\"?\"*", "\"path\":ab", "\"foo|baz\""] {
            assert_eq!(any(quoted), Vec::<&str>::new(), "{quoted}");
        }
        assert_eq!(any("ext:\"md;pdf\""), ["baz qux.md", "my report v2.pdf"]);
        assert_eq!(any("regex:\"^(foo|baz) \""), ["foo bar.txt", "baz qux.md"]);
        // `|` is not allowed in Windows file names, but in others it is.
        assert_eq!(found(&["a|b", "a", "b"], "\"a|b\"", SearchOptions::default()), ["a|b"]);
    }

    /// `[ ]` and `{ }` had a meaning in wildcard terms that nothing documented.
    #[test]
    fn only_star_and_question_mark_are_wildcards() {
        let files = ["foo[1].txt", "foo1.txt", "film 1.mkv", "film [1080p].mkv", "{abc}.txt", "a+b.txt"];
        let any = |text| found(&files, text, SearchOptions::default());
        assert_eq!(any("foo[1]*"), ["foo[1].txt"]);
        assert_eq!(any("*[1080p]*"), ["film [1080p].mkv"]);
        assert_eq!(any("*{abc*"), ["{abc}.txt"]);
        assert_eq!(any("a+?.txt"), ["a+b.txt"]);
    }

    /// `!folder:o` excludes the folders containing `o`. It used to negate only the text, so it
    /// meant "folders not containing `o`" and hid every file.
    #[test]
    fn negated_type_terms_exclude_the_whole_term() {
        assert_eq!(names("!folder:o"), ["big.bin", "main.rs", "Notes.TXT", "readme.md", "src"]);
        assert_eq!(names("!file:m"), ["big.bin", "docs", "Notes.TXT", "src"]);
        assert_eq!(names("!folder:\"o\""), names("!folder:o"));
        assert_eq!(names("!folder:s|z"), ["big.bin", "main.rs", "Notes.TXT", "readme.md"]);
    }

    /// 1.1 KB is 1126.4 bytes, but was cut to 1126 whichever way sizes were compared with it.
    #[test]
    fn fractional_sizes_compare_exactly() {
        let matches = |q: &str, size| parse_size_cmp(q).unwrap().matches(size);
        for (q, yes, no) in [
            ("<1.1kb", 1126, 1127),
            ("<=1.1kb", 1126, 1127),
            (">1.1kb", 1127, 1126),
            (">=1.1kb", 1127, 1126),
            ("1.1kb..2kb", 1127, 1126),
            ("0..1.1kb", 1126, 1127),
            ("<1kb", 1023, 1024),
            (">=1kb", 1024, 1023),
        ] {
            assert!(matches(q, yes) && !matches(q, no), "{q}");
        }
    }

    /// FC-09: out-of-range numbers are errors instead of panics (debug) or wrapped bounds (release).
    #[test]
    fn numeric_overflow_is_rejected() {
        let parse = |q: &str| Query::parse(q, SearchOptions::default());
        for q in [
            "size:9223372036854775807",
            "size:..9223372036854775807",
            "size:>99999999tb",
            "size:<9999999999999999999999",
            "dm:9223372036854775807y",
            "dm:999999999999999h",
        ] {
            assert!(parse(q).is_err(), "{q} was accepted");
        }
        // Large but representable values still work.
        assert_eq!(names("size:<8000000tb"), names("file:"));
        assert_eq!(names("dm:1000y"), names(""), "a span before 1601 matches every date");
        assert!(parse("size:9223372036854774784").is_ok());
    }

    /// A day ends at the next date's local midnight, not 24 hours after it starts, which is an
    /// hour off on a daylight-saving day. Checked against `local_midnight`, so it holds in any
    /// time zone; the dates cross a month end, a leap day and a year end.
    #[test]
    fn date_ranges_end_at_the_next_dates_midnight() {
        let m = local_midnight;
        let range = |q: &str| match parse_date_cmp(q).unwrap() {
            Cmp::Range(lo, hi) => (lo, hi),
            c => panic!("`{q}` gave {c:?}"),
        };
        assert_eq!(range("2026-03-29"), (m(2026, 3, 29), m(2026, 3, 30)));
        assert_eq!(range("2026-10-25"), (m(2026, 10, 25), m(2026, 10, 26)));
        assert_eq!(range("2024-02-28..2024-02-29"), (m(2024, 2, 28), m(2024, 3, 1)));
        assert_eq!(range("2026-12-31"), (m(2026, 12, 31), m(2027, 1, 1)));
        assert!(matches!(parse_date_cmp(">2026-03-31").unwrap(), Cmp::Ge(t) if t == m(2026, 4, 1)));
        assert!(matches!(parse_date_cmp("<=2026-02-28").unwrap(), Cmp::Lt(t) if t == m(2026, 3, 1)));
        assert!(matches!(parse_date_cmp("<2026-02-28").unwrap(), Cmp::Lt(t) if t == m(2026, 2, 28)));
    }

    /// With Match case, `ext:` compared lowercased extensions anyway: `ext:txt` found
    /// `Notes.TXT`. Without it, extensions still match in any case.
    #[test]
    fn extensions_follow_match_case() {
        let case = SearchOptions { match_case: true, ..Default::default() };
        assert!(run("ext:txt", case, Sort::default()).unwrap().is_empty());
        assert_eq!(run("ext:TXT", case, Sort::default()).unwrap(), ["Notes.TXT"]);
        assert_eq!(run("ext:txt", SearchOptions::default(), Sort::default()).unwrap(), ["Notes.TXT"]);
    }

    /// `dm:today` and `dm:24h` had no end, so files dated in the future matched them too.
    #[test]
    fn date_filters_end_today_and_now() {
        let (y, m, d) = local_today();
        let (ny, nm, nd) = add_days((y, m, d), 1);
        assert!(matches!(
            parse_date_cmp("today").unwrap(),
            Cmp::Range(lo, hi) if lo == local_midnight(y, m, d) && hi == local_midnight(ny, nm, nd)
        ));
        let Cmp::Range(_, end) = parse_date_cmp("24h").unwrap() else { panic!("24h has no end") };
        let next_year = now_filetime() + 365 * 86_400 * TICKS_PER_SEC;
        assert!(end <= now_filetime() + 1 && !Cmp::Range(0, end).matches(next_year));
    }

    #[test]
    fn regex_mode_and_match_path() {
        let opts = SearchOptions { regex: true, ..Default::default() };
        assert_eq!(run("^(main|big)\\.", opts, Sort::default()).unwrap(), ["big.bin", "main.rs"]);
        let opts = SearchOptions { match_path: true, ..Default::default() };
        assert_eq!(run("src", opts, Sort::default()).unwrap(), ["main.rs", "src"]);
    }

    /// The selection is found again in new results by name and path. Sorted by name that is a
    /// binary search; it must find every row in every order, same names on two drives included.
    #[test]
    fn find_row_finds_every_hit_in_every_order() {
        let mut b = VolumeBuilder::new('D');
        b.push("main.rs", 0, 0, 5, 5);
        let src = b.push("SRC", 0, ATTR_DIRECTORY, 0, 0);
        b.push("Main.rs", src, 0, 7, 7);
        b.push("readme.md", src, 0, 1, 1);
        let d = b.finish(Source::Walk, Duration::ZERO).unwrap();
        let index = Index::default().with_volume(Arc::new(sample())).with_volume(Arc::new(d));
        let q = Query::parse("", SearchOptions::default()).unwrap();
        for key in [SortKey::Name, SortKey::Path, SortKey::Size, SortKey::Modified] {
            for descending in [false, true] {
                let sort = Sort { key, descending };
                let hits = search(&index, &q, sort, &|| false).unwrap();
                for (row, h) in hits.iter().enumerate() {
                    assert_eq!(find_row(&index, &hits, sort, &Item::of(&index, *h)), Some(row), "{sort:?}");
                }
                for (name, path) in [("main.rs", r"E:\main.rs"), ("zzz", r"C:\zzz")] {
                    let item = Item { lower_name: name.into(), path: path.into() };
                    assert_eq!(find_row(&index, &hits, sort, &item), None);
                }
            }
        }
    }

    #[test]
    fn sorting_and_merging_across_volumes() {
        let size_desc = Sort { key: SortKey::Size, descending: true };
        assert_eq!(run("file:", SearchOptions::default(), size_desc).unwrap(), ["big.bin", "main.rs", "readme.md", "Notes.TXT"]);

        // Two volumes: names interleave in name order.
        let mut b = crate::index::VolumeBuilder::new('D');
        b.push("apple", 0, 0, 1, 1);
        b.push("zebra", 0, 0, 1, 1);
        let d = b.finish(crate::index::Source::Walk, Duration::ZERO).unwrap();
        let index = Index::default().with_volume(Arc::new(sample())).with_volume(Arc::new(d));
        let q = Query::parse("file:", SearchOptions::default()).unwrap();
        let hits = search(&index, &q, Sort::default(), &|| false).unwrap();
        let got: Vec<_> = hits.iter().map(|h| index.volume(h.vol).name(h.idx)).collect();
        assert_eq!(got, ["apple", "big.bin", "main.rs", "Notes.TXT", "readme.md", "zebra"]);
    }
}
