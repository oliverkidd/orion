//! A PLAN AT A GLANCE: what of a plan goes in front of the user when it
//! waits for approval away from the desk. A plan is written for the agent
//! that builds it — every file, step and check — and is far too long to
//! read on a phone. So orion asks Claude ([`CLAUDE_PLAN_GUIDANCE`]) to
//! open every plan with a short `## At a glance` section in a fixed shape
//! (what it solves, before → after, how it fits the code, the calls it
//! made), and the phone message shows that section alone, the whole plan
//! going in its thread. A plan written without one shows its title and
//! its opening, cut at a line ([`OPENING_CHARS`]).

/// What orion appends to Claude's system prompt so every plan opens with
/// the section [`glance`] lifts out. Claude, like the other guidance
/// (`--append-system-prompt`): ExitPlanMode is Claude's.
pub const CLAUDE_PLAN_GUIDANCE: &str = concat!(
    "[orion] When you write a plan for the user to approve (ExitPlanMode), open it with a section ",
    "headed exactly `## At a glance`, straight under the plan's `#` title. orion sends the user that ",
    "section alone (to their phone, the full plan in the thread), so it has to stand on its own and ",
    "read in under a minute: under 200 words, no build steps, no verification, no line numbers. Use ",
    "this shape, with a blank line between groups, and keep every bullet a short fragment, never a ",
    "paragraph or a list run together with commas:\n\n",
    "## At a glance\n\n",
    "**Solves:** one sentence, the problem as a user would notice it.\n\n",
    "**Before → after**\n",
    "- <thing>: <today> → <after this change>\n",
    "  (two to five bullets about what users see or do, the last `Unchanged: …`)\n\n",
    "**How**\n",
    "- `<module or file>`: what changes there, and which existing code or pattern it reuses\n",
    "  (two to four bullets, one area each, so the user can spot a wrong approach without the steps)\n\n",
    "**Your calls**\n",
    "- one bullet per choice the user might want otherwise (or `- none`)\n\n",
    "**Watch** (only when something is risky or goes against a recorded rule)\n",
    "- …\n\n",
    "Everything else (context, what you read, build steps, verification) goes after the section, as ",
    "detailed as the work needs. A plan whose first line orion asks to be something else (an ",
    "`ORION-VERDICT:` line) keeps it first.",
);

/// The heading [`glance`] looks for, any level, any case.
pub const HEADING: &str = "At a glance";

/// How much of a plan with no glance its opening shows.
pub const OPENING_CHARS: usize = 900;

/// What of a plan goes in front of the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glance {
    /// The plan's `#` title, without the `#`.
    pub title: Option<String>,
    /// The `At a glance` section's body; else the plan's opening.
    pub body: String,
    /// Whether `body` is the plan's own glance, not its opening.
    pub found: bool,
}

/// `plan` at a glance: its title and its `At a glance` section, ended by
/// the next heading of its level or above — or, without one, its title
/// and the start of what follows, cut at a line before
/// [`OPENING_CHARS`]. A `#` inside a fenced code block is no heading.
pub fn glance(plan: &str) -> Glance {
    let lines: Vec<&str> = plan.lines().collect();
    let heads = headings(&lines);
    let title_at = heads.iter().position(|h| matches!(h, Some((1, _))));
    let title = title_at
        .and_then(|i| heads[i])
        .map(|(_, text)| text.to_string());
    let at = heads.iter().enumerate().find_map(|(i, h)| {
        h.filter(|(_, text)| is_glance(text))
            .map(|(level, _)| (i, level))
    });
    if let Some((at, level)) = at {
        let end = heads[at + 1..]
            .iter()
            .position(|h| h.is_some_and(|(next, _)| next <= level))
            .map_or(lines.len(), |n| at + 1 + n);
        let body = lines[at + 1..end].join("\n").trim().to_string();
        if !body.is_empty() {
            return Glance {
                title,
                body,
                found: true,
            };
        }
    }
    // What follows the title; a verdict line above it stays.
    let rest: Vec<&str> = lines
        .iter()
        .enumerate()
        .filter(|(i, _)| Some(*i) != title_at)
        .map(|(_, l)| *l)
        .collect();
    Glance {
        title,
        body: opening(rest.join("\n").trim(), OPENING_CHARS),
        found: false,
    }
}

/// Each line's heading ([`heading`]), none inside a fenced code block.
fn headings<'a>(lines: &[&'a str]) -> Vec<Option<(usize, &'a str)>> {
    let mut fenced = false;
    lines
        .iter()
        .map(|line| {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
                return None;
            }
            (!fenced).then(|| heading(line)).flatten()
        })
        .collect()
}

/// A Markdown heading's level and text: `## Plan` is `(2, "Plan")`.
fn heading(line: &str) -> Option<(usize, &str)> {
    let line = line.trim_end();
    let text = line.trim_start_matches('#');
    let level = line.len() - text.len();
    (level > 0 && level <= 6 && text.starts_with(' ')).then(|| (level, text.trim()))
}

/// Whether a heading names the glance: `At a glance`, `At a glance:`, in
/// any case.
fn is_glance(text: &str) -> bool {
    text.trim_end_matches(':')
        .trim()
        .eq_ignore_ascii_case(HEADING)
}

/// The start of `text` up to `max` characters, cut at the last line
/// break that fits (else a space), `…` ending one that was cut.
fn opening(text: &str, max: usize) -> String {
    let Some((limit, _)) = text.char_indices().nth(max) else {
        return text.to_string();
    };
    let window = &text[..limit];
    let cut = window
        .rfind('\n')
        .or_else(|| window.rfind(' '))
        .filter(|at| *at > 0)
        .unwrap_or(limit);
    format!("{}…", window[..cut].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN: &str =
        "# RIPLO-1: Dock the legend left\n\n## At a glance\n\n**Solves:** it can't.\n\
**Before → after**\n- Grid: 3×2 → 3×3\n\n### Not a stop\n\nstill in\n\n## Build steps\n\n1. Model";

    #[test]
    fn the_glance_is_its_section_under_the_title() {
        let g = glance(PLAN);
        assert_eq!(g.title.as_deref(), Some("RIPLO-1: Dock the legend left"));
        assert_eq!(
            g.body,
            "**Solves:** it can't.\n**Before → after**\n- Grid: 3×2 → 3×3\n\n### Not a stop\n\nstill in"
        );
        assert!(g.found);
    }

    #[test]
    fn any_level_and_case_and_a_colon_still_name_it() {
        let g = glance("# T\n### at a GLANCE:\nshort\n## Steps\nlong");
        assert_eq!((g.body.as_str(), g.found), ("short", true));
        // At the end of the plan it runs to the end.
        assert_eq!(glance("## At a glance\nall of it\n").body, "all of it");
    }

    #[test]
    fn without_one_the_opening_shows_cut_at_a_line() {
        let long = format!(
            "# Title\n\n## Context\n\n{}",
            "a line of words\n".repeat(200)
        );
        let g = glance(&long);
        assert_eq!(g.title.as_deref(), Some("Title"));
        assert!(!g.found);
        assert!(g.body.starts_with("## Context\n\na line of words"));
        assert!(g.body.ends_with("words…"));
        assert!(g.body.chars().count() <= OPENING_CHARS + 1);
        // A short plan shows whole, no ellipsis.
        assert_eq!(
            glance("1. Back up\n2. Migrate").body,
            "1. Back up\n2. Migrate"
        );
    }

    #[test]
    fn an_empty_glance_falls_back_and_a_verdict_line_stays() {
        let g = glance("ORION-VERDICT: duplicate RIPLO-2\n# T\n## At a glance\n\n## Steps\nx");
        assert!(!g.found);
        assert!(g
            .body
            .starts_with("ORION-VERDICT: duplicate RIPLO-2\n## At a glance"));
    }

    #[test]
    fn a_hash_in_a_code_fence_is_no_heading() {
        let plan = "## At a glance\n\n**How**\n```sh\n# a comment\n## nor this\n```\n- `x.rs`: y\n## Steps";
        let g = glance(plan);
        assert_eq!(g.title, None);
        assert!(g.body.ends_with("```\n- `x.rs`: y"));
    }

    #[test]
    fn the_shape_the_guidance_asks_for_is_what_it_lifts() {
        let at = CLAUDE_PLAN_GUIDANCE
            .find("## At a glance\n")
            .expect("the shape");
        let shape = &CLAUDE_PLAN_GUIDANCE[at..];
        let shape = &shape[..shape.find("\n\nEverything else").expect("its end")];
        let g = glance(&format!("# T\n\n{shape}\n\n## Context\n\nlong"));
        assert!(g.found);
        assert!(g.body.starts_with("**Solves:**"));
        assert!(g.body.contains("**Before → after**\n- <thing>"));
        assert!(g.body.ends_with("- …"));
    }

    #[test]
    fn a_hash_without_a_space_is_no_heading() {
        assert_eq!(heading("#hashtag"), None);
        assert_eq!(heading("####### seven"), None);
        assert_eq!(heading("## Two  "), Some((2, "Two")));
    }
}
