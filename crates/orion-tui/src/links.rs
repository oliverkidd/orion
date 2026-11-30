//! URL and file-path detection over the visible vt100 screen, for
//! underlining links in the terminal pane and opening them on ⌥click (URLs
//! in the browser, paths in the editor modal). vt100 0.15 drops OSC 8
//! hyperlinks, so links are found by scanning the rendered cell text —
//! which also catches the plain `path:line` references agent CLIs print
//! (claude, cursor, codex) that never were hyperlinks to begin with.

/// A detected http(s) URL and the screen cells it occupies, as inclusive
/// `(row, col_start, col_end)` segments — one per screen row, so a link
/// wrapped at the pane edge carries a segment per visual row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermLink {
    pub url: String,
    pub segments: Vec<(u16, u16, u16)>,
}

impl TermLink {
    /// Whether the pane-relative `(col, row)` cell lies on this link.
    pub fn contains(&self, cell: (u16, u16)) -> bool {
        let (col, row) = cell;
        self.segments
            .iter()
            .any(|&(r, c0, c1)| r == row && (c0..=c1).contains(&col))
    }
}

/// A detected file reference and the screen cells it occupies (the
/// `TermLink` segment shape). `line` comes from a `:12`, `:12:5`, `#L12` or
/// `†L12` suffix when present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLink {
    pub path: String,
    pub line: Option<u64>,
    pub segments: Vec<(u16, u16, u16)>,
}

impl FileLink {
    /// Whether the pane-relative `(col, row)` cell lies on this link.
    pub fn contains(&self, cell: (u16, u16)) -> bool {
        let (col, row) = cell;
        self.segments
            .iter()
            .any(|&(r, c0, c1)| r == row && (c0..=c1).contains(&col))
    }
}

/// Scan the visible screen for http(s) URLs. Consecutive rows are joined
/// while `row_wrapped` says the line continues, so a URL split at the pane
/// edge still matches as one link.
pub fn visible_links(screen: &vt100::Screen) -> Vec<TermLink> {
    let mut links = Vec::new();
    for_each_logical_line(screen, |line| scan_line(line, &mut links));
    links
}

/// Scan the visible screen for file-path references (`src/app.rs:12`,
/// `Cargo.toml`, `/abs/path.py`, `a/diff/path.ts`), joining wrapped rows
/// the way `visible_links` does.
///
/// A path the CLI broke across rows itself is joined too. Claude (Ink)
/// wraps its own text, hard-breaking a word longer than its column — a
/// `/private/tmp/claude-501/…/scratchpad/plan.md` almost always is — and
/// ends each row with a real line break, so the terminal never marks the
/// row wrapped and the scan would see a dead head and a tail that names
/// nothing. A path running to a row's end is joined with the path
/// starting the next row(s) when `is_file` says the joined path is one
/// (resolved as a click would: against the session's worktree).
pub fn visible_file_links(screen: &vt100::Screen, is_file: impl Fn(&str) -> bool) -> Vec<FileLink> {
    let mut lines: Vec<Vec<(char, (u16, u16))>> = Vec::new();
    for_each_logical_line(screen, |line| lines.push(line.to_vec()));
    let mut links = Vec::new();
    // Where each line's scan starts: past a path a hard break carried onto it.
    let mut from = vec![0; lines.len()];
    let mut i = 0;
    while i < lines.len() {
        let line = &lines[i];
        match hard_wrapped_path(&lines, i, from[i], &is_file) {
            Some(joined) => {
                scan_file_line(&line[from[i]..joined.head], &mut links);
                links.push(joined.link);
                from[joined.last] = joined.resume;
                i = joined.last;
            }
            None => {
                scan_file_line(&line[from[i]..], &mut links);
                i += 1;
            }
        }
    }
    links
}

/// Rows a hard-broken path is followed across, at most.
const MAX_HARD_WRAP_ROWS: usize = 8;

/// A path [`hard_wrapped_path`] joined across rows: the link, where it
/// starts on its first line (`head`), and the line it ends on (`last`)
/// with the index that line's scan resumes from.
struct HardWrapped {
    link: FileLink,
    head: usize,
    last: usize,
    resume: usize,
}

/// The path that runs off the end of `lines[i]` (scanned from `from`) and
/// carries on at the start of the line(s) after, when `is_file` says the
/// joined path is a file. The longest join that is one wins, so a path
/// spanning three rows isn't cut at the second.
fn hard_wrapped_path(
    lines: &[Vec<(char, (u16, u16))>],
    i: usize,
    from: usize,
    is_file: &impl Fn(&str) -> bool,
) -> Option<HardWrapped> {
    let line = &lines[i];
    let end = last_nonblank(line)? + 1;
    if end <= from || !is_path_char(line[end - 1].0) {
        return None;
    }
    let mut head = end;
    while head > from && is_path_char(line[head - 1].0) {
        head -= 1;
    }
    // A URL owns its span, here as in the scan.
    let word = line[..head]
        .iter()
        .rposition(|&(c, _)| c == ' ')
        .map_or(0, |p| p + 1);
    let in_url = line[word..end]
        .windows(3)
        .any(|w| matches!(w, [(':', _), ('/', _), ('/', _)]));
    if in_url {
        return None;
    }
    let mut pieces: Vec<(char, (u16, u16))> = line[head..end].to_vec();
    // (line, where its piece starts, the join through the rest of it)
    let mut tries = Vec::new();
    for (j, next) in lines
        .iter()
        .enumerate()
        .skip(i + 1)
        .take(MAX_HARD_WRAP_ROWS)
    {
        let Some(h0) = first_nonblank(next) else {
            break;
        };
        let h1 = h0
            + next[h0..]
                .iter()
                .take_while(|&&(c, _)| is_path_char(c))
                .count();
        if h1 == h0 {
            break;
        }
        let mut joined = pieces.clone();
        // The rest of the row, so a `:12` after the path is read too.
        joined.extend_from_slice(&next[h0..]);
        tries.push((j, h0, pieces.len(), joined));
        // Only a row the path fills can carry it on to the next.
        if last_nonblank(next) != Some(h1 - 1) {
            break;
        }
        pieces.extend_from_slice(&next[h0..h1]);
    }
    tries
        .into_iter()
        .rev()
        .find_map(|(last, h0, before, joined)| {
            let (token, line_no, len) = read_path(&joined, 0);
            // A slash in it, so a word ending one row of prose and a name
            // starting the next aren't asked of the disk.
            let path = token.contains('/') && path_qualifies(&token, line_no.is_some());
            (path && is_file(&token)).then(|| HardWrapped {
                link: FileLink {
                    path: token,
                    line: line_no,
                    segments: segments_of(&joined[..len]),
                },
                head,
                last,
                resume: h0 + len - before,
            })
        })
}

fn first_nonblank(line: &[(char, (u16, u16))]) -> Option<usize> {
    line.iter().position(|&(c, _)| c != ' ')
}

fn last_nonblank(line: &[(char, (u16, u16))]) -> Option<usize> {
    line.iter().rposition(|&(c, _)| c != ' ')
}

/// The cells of `span` as one inclusive `(row, col_start, col_end)`
/// segment per run of adjacent cells.
fn segments_of(span: &[(char, (u16, u16))]) -> Vec<(u16, u16, u16)> {
    let mut segments: Vec<(u16, u16, u16)> = Vec::new();
    for &(_, (col, row)) in span {
        match segments.last_mut() {
            Some(seg) if seg.0 == row && seg.2 + 1 == col => seg.2 = col,
            _ => segments.push((row, col, col)),
        }
    }
    segments
}

/// Walk the screen one logical line at a time: each entry is a char plus
/// the cell it came from, so match offsets map straight back to screen
/// coordinates. `wrapped` rows flow into the next with no line break.
fn for_each_logical_line(screen: &vt100::Screen, mut f: impl FnMut(&[(char, (u16, u16))])) {
    let (rows, cols) = screen.size();
    let mut line: Vec<(char, (u16, u16))> = Vec::new();
    for row in 0..rows {
        for col in 0..cols {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let contents = cell.contents();
            // An empty cell is a gap — it terminates any URL/path run.
            let ch = contents.chars().next().unwrap_or(' ');
            line.push((ch, (col, row)));
        }
        if !screen.row_wrapped(row) {
            f(&line);
            line.clear();
        }
    }
    if !line.is_empty() {
        f(&line);
    }
}

fn scan_line(line: &[(char, (u16, u16))], links: &mut Vec<TermLink>) {
    let n = line.len();
    let mut i = 0;
    while i < n {
        let Some(scheme_len) = scheme_at(line, i) else {
            i += 1;
            continue;
        };
        let mut end = i + scheme_len;
        while end < n && is_url_char(line[end].0) {
            end += 1;
        }
        // Trailing punctuation is almost always sentence/markup context
        // ("see https://x.dev." / "(https://x.dev)"), not part of the URL.
        while end > i + scheme_len
            && matches!(
                line[end - 1].0,
                '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}'
            )
        {
            end -= 1;
        }
        if end == i + scheme_len {
            // Bare scheme with no host — not a link.
            i = end;
            continue;
        }
        let url: String = line[i..end].iter().map(|&(c, _)| c).collect();
        let segments = segments_of(&line[i..end]);
        links.push(TermLink { url, segments });
        i = end;
    }
}

/// Scan one logical line for file-path references.
fn scan_file_line(line: &[(char, (u16, u16))], links: &mut Vec<FileLink>) {
    let n = line.len();
    let mut i = 0;
    while i < n {
        // URLs own their span: `example.com/x.rs` inside one is not a file.
        if let Some(len) = scheme_at(line, i) {
            let mut end = i + len;
            while end < n && is_url_char(line[end].0) {
                end += 1;
            }
            i = end;
            continue;
        }
        if !is_path_char(line[i].0) {
            i += 1;
            continue;
        }
        let (token, line_no, end) = read_path(line, i);
        if path_qualifies(&token, line_no.is_some()) {
            links.push(FileLink {
                path: token,
                line: line_no,
                segments: segments_of(&line[i..end]),
            });
        }
        i = end;
    }
}

/// The path-character run starting at `start`: its token (trailing dots
/// dropped), the line its `:12`-style suffix names, and the index past
/// the run and suffix.
fn read_path(line: &[(char, (u16, u16))], start: usize) -> (String, Option<u64>, usize) {
    let n = line.len();
    let mut end = start;
    while end < n && is_path_char(line[end].0) {
        end += 1;
    }
    // A trailing dot is sentence context ("see src/app.rs."), never an
    // extension.
    let mut tok_end = end;
    while tok_end > start && line[tok_end - 1].0 == '.' {
        tok_end -= 1;
    }
    let token: String = line[start..tok_end].iter().map(|&(c, _)| c).collect();
    let (line_no, suffix_len) = if tok_end == end {
        line_suffix(&line[end..])
    } else {
        (None, 0) // "src/app.rs." — the dot severs any suffix
    };
    (token, line_no, end + suffix_len)
}

/// Parse a `:12`, `:12:5` (line:col), `#L12`, or `†L12` suffix at the head
/// of `rest`. Returns the line number and how many cells the suffix spans.
fn line_suffix(rest: &[(char, (u16, u16))]) -> (Option<u64>, usize) {
    let digits = |from: usize| -> usize {
        rest[from..]
            .iter()
            .take_while(|&&(c, _)| c.is_ascii_digit())
            .count()
    };
    // ":<line>" (optionally ":<col>"), the claude/cursor shape.
    if rest.first().is_some_and(|&(c, _)| c == ':') {
        let d = digits(1);
        // Digits running into a word (":12abc") are not a line reference.
        let word_after = |at: usize| {
            rest.get(at)
                .is_some_and(|&(c, _)| c.is_ascii_alphanumeric())
        };
        if d > 0 && !word_after(1 + d) {
            let line: u64 = rest[1..1 + d]
                .iter()
                .map(|&(c, _)| c)
                .collect::<String>()
                .parse()
                .unwrap_or(1);
            let mut len = 1 + d;
            // Column suffix: consumed so the underline covers it, ignored.
            if rest.get(len).is_some_and(|&(c, _)| c == ':') {
                let cd = digits(len + 1);
                if cd > 0 && !word_after(len + 1 + cd) {
                    len += 1 + cd;
                }
            }
            return (Some(line.max(1)), len);
        }
    }
    // "#L12" (github) / "†L12" (codex citations).
    if rest.first().is_some_and(|&(c, _)| c == '#' || c == '†')
        && rest.get(1).is_some_and(|&(c, _)| c == 'L')
    {
        let d = digits(2);
        if d > 0 {
            let line: u64 = rest[2..2 + d]
                .iter()
                .map(|&(c, _)| c)
                .collect::<String>()
                .parse()
                .unwrap_or(1);
            return (Some(line.max(1)), 2 + d);
        }
    }
    (None, 0)
}

/// A typed `path:42` — or `path:42:7`, `path#L42` — as the path and its
/// line: the suffix [`line_suffix`] reads after a path on screen, here at
/// the end of a whole string (`orion open src/a.rs:42`, `a.rs:42` typed in
/// Go to file). No suffix, or one with more after it, is all path.
pub fn split_line_suffix(text: &str) -> (&str, Option<u64>) {
    let cells: Vec<(char, (u16, u16))> = text.chars().map(|c| (c, (0, 0))).collect();
    let mut byte = 0;
    for (i, &(c, _)) in cells.iter().enumerate() {
        if i > 0 {
            if let (Some(line), len) = line_suffix(&cells[i..]) {
                if i + len == cells.len() {
                    return (&text[..byte], Some(line));
                }
            }
        }
        byte += c.len_utf8();
    }
    (text, None)
}

/// Whether a token reads as a file path rather than prose. Tokens with a
/// directory separator need a plausible extension (or an explicit line
/// suffix) so "and/or" and "24/7" stay prose; bare filenames additionally
/// need a well-known source extension so "example.com" and "e.g" stay
/// prose too.
fn path_qualifies(token: &str, has_line: bool) -> bool {
    if token.len() < 3 || token.ends_with('/') || token.starts_with("//") {
        return false;
    }
    let name = token.rsplit('/').next().unwrap_or(token);
    // Extension = letters/digits after the last dot, at least one letter
    // (so "1.2.3" is a version, not a file). Empty stems ok: `config/.env`.
    let ext = name.rsplit_once('.').map(|(_, e)| e).filter(|e| {
        (1..=9).contains(&e.len())
            && e.chars().all(|c| c.is_ascii_alphanumeric())
            && e.chars().any(|c| c.is_ascii_alphabetic())
    });
    if token.contains('/') {
        ext.is_some() || has_line
    } else {
        ext.is_some_and(|e| KNOWN_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
    }
}

/// Extensions that make a bare (slash-less) filename clickable.
const KNOWN_EXTENSIONS: &[&str] = &[
    "bash", "c", "cc", "cfg", "cjs", "conf", "cpp", "cs", "css", "dart", "env", "erl", "ex", "exs",
    "fish", "go", "gql", "graphql", "h", "hpp", "hs", "htm", "html", "ini", "ipynb", "java", "js",
    "json", "jsx", "kt", "kts", "less", "lock", "lua", "md", "mjs", "php", "prisma", "proto", "py",
    "rb", "rs", "scss", "sh", "sql", "svelte", "swift", "tf", "toml", "ts", "tsx", "txt", "vue",
    "xml", "yaml", "yml", "zig", "zsh",
];

/// Characters a path token may contain. `:`, `#` and `†` are excluded —
/// line suffixes are parsed separately — as are quotes, backticks,
/// parens/brackets and all non-ASCII, so `Read(src/app.rs)` and box-drawing
/// borders never glue onto a path.
fn is_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '~' | '+' | '@')
}

/// Length of the URL scheme starting at `at`, if any (case-insensitive).
fn scheme_at(line: &[(char, (u16, u16))], at: usize) -> Option<usize> {
    // Asked of every cell on screen, every frame: turn away the ones that
    // cannot start either scheme before walking both.
    if !matches!(line.get(at), Some(('h' | 'H', _))) {
        return None;
    }
    for scheme in ["https://", "http://"] {
        let len = scheme.len();
        if line.len() >= at + len
            && line[at..at + len]
                .iter()
                .zip(scheme.chars())
                .all(|(&(a, _), b)| a.to_ascii_lowercase() == b)
        {
            return Some(len);
        }
    }
    None
}

/// RFC 3986-ish URL character set (quotes, angle brackets, backticks and all
/// non-ASCII excluded, so box-drawing borders never glue onto a link).
fn is_url_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '-' | '.'
                | '_'
                | '~'
                | ':'
                | '/'
                | '?'
                | '#'
                | '['
                | ']'
                | '@'
                | '!'
                | '$'
                | '&'
                | '('
                | ')'
                | '*'
                | '+'
                | ','
                | ';'
                | '='
                | '%'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen_links(cols: u16, data: &[u8]) -> Vec<TermLink> {
        let mut parser = vt100::Parser::new(24, cols, 0);
        parser.process(data);
        visible_links(parser.screen())
    }

    #[test]
    fn finds_url_and_trims_trailing_punctuation() {
        let links = screen_links(80, b"see https://example.com/foo. done");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url, "https://example.com/foo");
        assert_eq!(links[0].segments, vec![(0, 4, 26)]);
        assert!(links[0].contains((4, 0)));
        assert!(links[0].contains((26, 0)));
        assert!(!links[0].contains((27, 0)));
        assert!(!links[0].contains((4, 1)));
    }

    #[test]
    fn finds_multiple_urls_on_one_row() {
        let links = screen_links(80, b"http://a.dev and https://b.dev/x");
        let urls: Vec<&str> = links.iter().map(|l| l.url.as_str()).collect();
        assert_eq!(urls, ["http://a.dev", "https://b.dev/x"]);
    }

    #[test]
    fn joins_wrapped_rows_into_one_link() {
        // 20 columns: the URL hard-wraps mid-token onto row 1.
        let links = screen_links(20, b"go https://example.com/long/path now");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url, "https://example.com/long/path");
        // Row 0 cols 3..=19, continuing on row 1 from col 0.
        assert_eq!(links[0].segments[0], (0, 3, 19));
        assert_eq!(links[0].segments[1].0, 1);
        assert!(links[0].contains((0, 1)));
    }

    #[test]
    fn hard_line_breaks_do_not_join() {
        let links = screen_links(80, b"https://a.dev\r\ncom/path");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url, "https://a.dev");
    }

    #[test]
    fn bare_scheme_is_not_a_link() {
        assert!(screen_links(80, b"the https:// prefix").is_empty());
        assert!(screen_links(80, b"no links here").is_empty());
    }

    fn screen_files(cols: u16, data: &[u8]) -> Vec<FileLink> {
        let mut parser = vt100::Parser::new(24, cols, 0);
        parser.process(data);
        visible_file_links(parser.screen(), |_| false)
    }

    #[test]
    fn finds_claude_style_path_with_line() {
        let files = screen_files(80, b"see crates/orion-tui/src/ui.rs:1226 for it");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "crates/orion-tui/src/ui.rs");
        assert_eq!(files[0].line, Some(1226));
        // The underline (and click target) covers the ":1226" suffix too.
        assert!(files[0].contains((4, 0)));
        assert!(files[0].contains((34, 0)));
        assert!(!files[0].contains((35, 0)));
    }

    #[test]
    fn line_col_and_github_and_codex_suffixes() {
        let files = screen_files(
            80,
            "a src/x.ts:12:5 b src/y.go#L7 c src/z.py\u{2020}L42".as_bytes(),
        );
        let got: Vec<(&str, Option<u64>)> =
            files.iter().map(|f| (f.path.as_str(), f.line)).collect();
        assert_eq!(
            got,
            [
                ("src/x.ts", Some(12)),
                ("src/y.go", Some(7)),
                ("src/z.py", Some(42)),
            ]
        );
    }

    /// A typed location splits into its path and line, in each spelling
    /// the screen scan reads; anything else stays whole.
    #[test]
    fn a_typed_location_splits_into_path_and_line() {
        assert_eq!(split_line_suffix("src/a.rs:42"), ("src/a.rs", Some(42)));
        assert_eq!(split_line_suffix("src/a.rs:42:7"), ("src/a.rs", Some(42)));
        assert_eq!(split_line_suffix("src/a.rs#L9"), ("src/a.rs", Some(9)));
        assert_eq!(split_line_suffix("a.rs:0"), ("a.rs", Some(1)));
        assert_eq!(split_line_suffix("src/a.rs"), ("src/a.rs", None));
        assert_eq!(split_line_suffix("a.rs:"), ("a.rs:", None));
        assert_eq!(split_line_suffix("a.rs:4x"), ("a.rs:4x", None));
        assert_eq!(split_line_suffix(":42"), (":42", None), "no path");
        assert_eq!(split_line_suffix("é.md:3"), ("é.md", Some(3)));
    }

    #[test]
    fn plain_path_and_trailing_period() {
        let files = screen_files(80, b"edited src/app.rs. done");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/app.rs");
        assert_eq!(files[0].line, None);
    }

    #[test]
    fn tool_header_parens_do_not_glue() {
        let files = screen_files(80, b"Read(crates/orion/src/main.rs)");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "crates/orion/src/main.rs");
    }

    #[test]
    fn bare_filenames_need_a_known_extension() {
        assert_eq!(
            screen_files(80, b"check Cargo.toml please")[0].path,
            "Cargo.toml"
        );
        assert!(screen_files(80, b"visit example.com today").is_empty());
        assert!(screen_files(80, b"e.g. this, i.e. that").is_empty());
    }

    #[test]
    fn prose_slashes_and_versions_are_not_paths() {
        assert!(screen_files(80, b"and/or 24/7 TCP/IP v1.2.3 either/or").is_empty());
    }

    #[test]
    fn paths_inside_urls_are_urls() {
        assert!(screen_files(80, b"https://x.dev/src/app.rs:12").is_empty());
    }

    #[test]
    fn absolute_and_diff_prefixed_paths_match() {
        let files = screen_files(80, b"--- a/src/lib.rs and /Users/x/proj/main.py:3");
        let got: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(got, ["a/src/lib.rs", "/Users/x/proj/main.py"]);
        assert_eq!(files[1].line, Some(3));
    }

    /// Claude's own wrapping: a path longer than its column broken over
    /// rows with real line breaks and the column's indent before each
    /// continuation, as the scratchpad paths it prints are.
    const HARD_WRAPPED: &[u8] = concat!(
        "saved to /private/tmp/claude-501/-Users-x-Projects\r\n",
        "  -orion-wt/9c794a2b-5f1a/scratchpad/plan\r\n",
        "  .md:12 and src/app.rs too",
    )
    .as_bytes();
    const SCRATCH: &str =
        "/private/tmp/claude-501/-Users-x-Projects-orion-wt/9c794a2b-5f1a/scratchpad/plan.md";

    fn hard_files(is_file: impl Fn(&str) -> bool) -> Vec<FileLink> {
        let mut parser = vt100::Parser::new(24, 60, 0);
        parser.process(HARD_WRAPPED);
        visible_file_links(parser.screen(), is_file)
    }

    #[test]
    fn a_path_claude_broke_across_rows_is_one_link_when_it_is_a_file() {
        let files = hard_files(|p| p == SCRATCH);
        let got: Vec<(&str, Option<u64>)> =
            files.iter().map(|f| (f.path.as_str(), f.line)).collect();
        assert_eq!(got, [(SCRATCH, Some(12)), ("src/app.rs", None)]);
        // Every row of it clicks, the `:12` too, and not the indents.
        assert_eq!(
            files[0].segments,
            [(0, 9, 49), (1, 2, 40), (2, 2, 7)],
            "{:?}",
            files[0].segments
        );
        assert!(!files[0].contains((1, 1)));
    }

    #[test]
    fn a_shorter_join_wins_when_only_it_is_a_file() {
        // The second row fills its line, but the file ends with it.
        let mut parser = vt100::Parser::new(24, 40, 0);
        parser.process(b"see /tmp/a/b\r\n  /c.md\r\n  x.rs here");
        let files = visible_file_links(parser.screen(), |p| p == "/tmp/a/b/c.md");
        let got: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(got, ["/tmp/a/b/c.md", "x.rs"]);
        assert_eq!(files[0].segments, [(0, 4, 11), (1, 2, 6)]);
    }

    #[test]
    fn broken_rows_that_join_to_no_file_scan_as_they_did() {
        let files = hard_files(|_| false);
        let got: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        // What qualifies on its own row: the stray `.md` a click used to
        // go looking for in the worktree.
        assert_eq!(got, [".md", "src/app.rs"]);
    }

    #[test]
    fn prose_and_urls_are_not_joined_across_rows() {
        let mut parser = vt100::Parser::new(24, 40, 0);
        parser.process(b"see https://x.dev/a/b\r\n/c.md and the\r\nnotes.md here");
        let files = visible_file_links(parser.screen(), |_| true);
        let got: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(got, ["/c.md", "notes.md"]);
    }

    #[test]
    fn wrapped_path_joins_across_rows() {
        // 20 columns: the path hard-wraps onto row 1.
        let files = screen_files(20, b"in crates/orion-tui/src/app.rs:5 x");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "crates/orion-tui/src/app.rs");
        assert_eq!(files[0].line, Some(5));
        assert_eq!(files[0].segments.len(), 2);
    }
}
