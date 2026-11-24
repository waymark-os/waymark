//! `excerpt(text, max_chars, keep=, around=, lines=)`: cut a text to a size
//! for a model, keeping whole lines, and mark every gap where it happens
//! (design 5.15). The markers are plain text, so the cut is visible to the
//! model however the text reaches it (a prompt built with `+`, an f-string,
//! or `inputs=`), and `model.last.cuts` finds them again in what was sent.

use crate::stone_ast::{Expr, Stmt};
use crate::stone_record_access::for_each_child;

/// Where a text is kept when nothing else is said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Keep {
    Start,
    End,
    Ends,
}

impl Keep {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "start" => Some(Self::Start),
            "end" => Some(Self::End),
            "ends" => Some(Self::Ends),
            _ => None,
        }
    }
}

/// A place to keep: lines containing a string, or a 1-based line number.
#[derive(Clone, Debug)]
pub(crate) enum Around {
    Text(String),
    Line(usize),
}

/// The smallest `max_chars` accepted: room for a marker and some text.
pub(crate) const MIN_CHARS: usize = 200;
/// The longest a gap marker can be; reserved for each gap while choosing.
const MARKER_RESERVE: usize = 64;
const MARKER_OPEN: &str = "[... ";
const MARKER_CLOSE: &str = " left out ...]";

fn with_commas(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn line_marker(chars: usize, first: usize, last: usize) -> String {
    let lines = if first == last {
        format!("line {first}")
    } else {
        format!("lines {first}-{last}")
    };
    format!("{MARKER_OPEN}{} characters, {lines},{MARKER_CLOSE}\n", with_commas(chars))
}

fn char_marker(chars: usize) -> String {
    format!("{MARKER_OPEN}{} characters{MARKER_CLOSE}", with_commas(chars))
}

/// Cut `text` to at most `max_chars` characters (markers included).
/// Text that fits is returned unchanged.
pub(crate) fn excerpt(text: &str, max_chars: usize, keep: Keep, around: &[Around], window: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let sizes: Vec<usize> = lines.iter().map(|line| line.chars().count()).collect();

    // Lines that match a place, in the order the places were given.
    let mut matched = Vec::new();
    let mut unmatched = Vec::new();
    for place in around {
        let before = matched.len();
        match place {
            Around::Text(needle) if !needle.is_empty() => {
                matched.extend(
                    lines
                        .iter()
                        .enumerate()
                        .filter(|(_, line)| contains_word(line, needle))
                        .map(|(index, _)| index),
                );
            }
            Around::Line(number) if *number >= 1 && *number <= lines.len() => matched.push(number - 1),
            _ => {}
        }
        if matched.len() == before {
            unmatched.push(match place {
                Around::Text(needle) => format!("{needle:?}"),
                Around::Line(number) => format!("line {number}"),
            });
        }
    }
    let note = if !around.is_empty() && matched.is_empty() {
        format!("[excerpt: no line matches {}]\n", unmatched.join(", "))
    } else {
        String::new()
    };
    let budget = max_chars.saturating_sub(note.chars().count());

    let mut pick = Pick {
        kept: vec![false; lines.len()],
        sizes: &sizes,
        used: 0,
        gaps: 1,
        budget,
    };

    for &line in &matched {
        // The matched line first, then its neighbours outward.
        if !pick.take(line) {
            continue;
        }
        for distance in 1..=window {
            let mut any = false;
            if line >= distance {
                any |= pick.take(line - distance);
            }
            if line + distance < lines.len() {
                any |= pick.take(line + distance);
            }
            if !any {
                break;
            }
        }
    }
    // Space left: widen the regions around the places, three lines down
    // for each line up (a definition continues downward), until a round
    // adds nothing.
    let placed: Vec<usize> = matched.iter().copied().filter(|&line| pick.kept[line]).collect();
    let (mut below, mut above) = (window + 1, window + 1);
    while !placed.is_empty() && (below < lines.len() || above < lines.len()) {
        let mut any = false;
        for _ in 0..3 {
            for &line in &placed {
                if line + below < lines.len() {
                    any |= pick.take(line + below);
                }
            }
            below += 1;
        }
        for &line in &placed {
            if line >= above {
                any |= pick.take(line - above);
            }
        }
        above += 1;
        if !any {
            break;
        }
    }
    let fill = if around.is_empty() { keep } else { Keep::Start };
    match fill {
        Keep::Start => {
            for index in 0..lines.len() {
                if !pick.take(index) {
                    break;
                }
            }
        }
        Keep::End => {
            for index in (0..lines.len()).rev() {
                if !pick.take(index) {
                    break;
                }
            }
        }
        Keep::Ends => {
            let (mut low, mut high) = (0usize, lines.len());
            let mut low_open = true;
            let mut high_open = true;
            while (low_open || high_open) && low < high {
                if low_open {
                    low_open = pick.take(low);
                    if low_open {
                        low += 1;
                    }
                }
                if high_open && low < high {
                    high_open = pick.take(high - 1);
                    if high_open {
                        high -= 1;
                    }
                }
            }
        }
    }

    // Whole lines could not fill half the space (a few very long lines):
    // cut by characters instead.
    let Pick { kept, used, .. } = pick;
    if used * 2 < budget {
        return note + &char_excerpt(text, total, budget, keep, &matched, &lines);
    }

    let mut out = note;
    let mut index = 0;
    while index < lines.len() {
        if kept[index] {
            out.push_str(lines[index]);
            index += 1;
            continue;
        }
        let first = index;
        let mut chars = 0;
        while index < lines.len() && !kept[index] {
            chars += sizes[index];
            index += 1;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&line_marker(chars, first + 1, index));
    }
    out
}

/// The lines chosen so far, their size, and the gaps between them.
struct Pick<'a> {
    kept: Vec<bool>,
    sizes: &'a [usize],
    used: usize,
    /// Runs of lines not kept: each becomes one marker.
    gaps: usize,
    budget: usize,
}

impl Pick<'_> {
    /// Keep line `index` if it fits with a marker for every gap the kept
    /// set then has. True when the line is (now) kept.
    fn take(&mut self, index: usize) -> bool {
        if self.kept[index] {
            return true;
        }
        let left_gap = index > 0 && !self.kept[index - 1];
        let right_gap = index + 1 < self.kept.len() && !self.kept[index + 1];
        let gaps = match (left_gap, right_gap) {
            (true, true) => self.gaps + 1,
            (false, false) => self.gaps - 1,
            _ => self.gaps,
        };
        if self.used + self.sizes[index] + gaps * MARKER_RESERVE > self.budget {
            return false;
        }
        self.kept[index] = true;
        self.used += self.sizes[index];
        self.gaps = gaps;
        true
    }
}

/// `needle` occurs in `line` and does not continue an identifier at
/// either end: `def run` matches `def run(self):`, not `def run_all():`.
fn contains_word(line: &str, needle: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let starts_word = needle.chars().next().is_some_and(word);
    let ends_word = needle.chars().last().is_some_and(word);
    line.match_indices(needle).any(|(at, _)| {
        let before_ok = !starts_word || !line[..at].chars().next_back().is_some_and(word);
        let after_ok = !ends_word || !line[at + needle.len()..].chars().next().is_some_and(word);
        before_ok && after_ok
    })
}

/// Before-run warning: `around=` given only definition keywords
/// (`["def ", "class "]`) matches every definition, so the space is spread
/// over the first lines of each instead of kept near the code wanted. Such a
/// list counts when it is `around=` itself, or anywhere in a program that
/// calls `excerpt(..., around=...)` (passed through a helper function).
pub(crate) fn around_warnings(statements: &[Stmt]) -> Vec<String> {
    let mut lists = Vec::new();
    let mut uses_around = false;
    visit_statements(statements, &mut |expr| {
        if let Expr::Call(call) = expr {
            if call.name == "excerpt" && call.named.iter().any(|(name, _)| name == "around") {
                uses_around = true;
            }
        }
        if let Some(text) = keyword_only_list(expr) {
            lists.push(text);
        }
    });
    if !uses_around {
        return Vec::new();
    }
    lists.sort();
    lists.dedup();
    lists
        .into_iter()
        .map(|text| {
            format!(
                "excerpt(..., around={text}) matches every definition in the text, so the space is spread over the first lines of each and the code you need is likely cut. Name the functions or classes to keep (`around=[\"def _cstack\"]`), for example ones an earlier step found, or pass line numbers from search() hits"
            )
        })
        .collect()
}

/// `["def ", "class "]` and the like, shown as written.
fn keyword_only_list(expr: &Expr) -> Option<String> {
    let Expr::List(values) = expr else {
        return None;
    };
    let mut shown = Vec::new();
    for value in values {
        let Expr::String(text) = value else {
            return None;
        };
        if !matches!(text.trim(), "def" | "class" | "async def") {
            return None;
        }
        shown.push(format!("{text:?}"));
    }
    (!shown.is_empty()).then(|| format!("[{}]", shown.join(", ")))
}

pub(crate) fn visit_statements<'a>(statements: &'a [Stmt], visit: &mut dyn FnMut(&'a Expr)) {
    fn visit_expr<'a>(expr: &'a Expr, visit: &mut dyn FnMut(&'a Expr)) {
        visit(expr);
        for_each_child(expr, &mut |child, _| visit_expr(child, visit));
    }
    for statement in statements {
        match statement {
            Stmt::Assign { value, .. } | Stmt::AugAssign { value, .. } => visit_expr(value, visit),
            Stmt::For { iter, body, .. } => {
                visit_expr(iter, visit);
                visit_statements(body, visit);
            }
            Stmt::While { condition, body, .. } => {
                visit_expr(condition, visit);
                visit_statements(body, visit);
            }
            Stmt::If {
                condition,
                then_branch,
                else_branch,
            } => {
                visit_expr(condition, visit);
                visit_statements(then_branch, visit);
                visit_statements(else_branch, visit);
            }
            Stmt::With { context, body, .. } => {
                visit_expr(context, visit);
                visit_statements(body, visit);
            }
            Stmt::Try { body, handlers } => {
                visit_statements(body, visit);
                for handler in handlers {
                    visit_statements(&handler.body, visit);
                }
            }
            Stmt::FunctionDef(function) => visit_statements(&function.body, visit),
            Stmt::Raise(Some(value)) | Stmt::Return(Some(value)) | Stmt::Expr(value) => visit_expr(value, visit),
            _ => {}
        }
    }
}

/// Character cut for text whose lines are too long to keep whole: the
/// region around the first matched line, else by `keep`.
fn char_excerpt(text: &str, total: usize, budget: usize, keep: Keep, matched: &[usize], lines: &[&str]) -> String {
    let chars: Vec<char> = text.chars().collect();
    let room = budget.saturating_sub(2 * MARKER_RESERVE).max(1);
    let (start, end) = if let Some(&line) = matched.first() {
        let offset: usize = lines[..line].iter().map(|l| l.chars().count()).sum();
        let start = offset.saturating_sub(room / 4);
        (start, (start + room).min(total))
    } else {
        match keep {
            Keep::Start => (0, room),
            Keep::End => (total - room, total),
            Keep::Ends => {
                let head = room / 2;
                let tail = room - head;
                let mut out: String = chars[..head].iter().collect();
                out.push('\n');
                out.push_str(&char_marker(total - head - tail));
                out.push('\n');
                out.extend(&chars[total - tail..]);
                return out;
            }
        }
    };
    let mut out = String::new();
    if start > 0 {
        out.push_str(&char_marker(start));
        out.push('\n');
    }
    out.extend(&chars[start..end]);
    if end < total {
        out.push('\n');
        out.push_str(&char_marker(total - end));
    }
    out
}

/// One gap marker found in a text sent to a model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Gap {
    pub(crate) chars: usize,
    pub(crate) lines: Option<(usize, usize)>,
}

/// The gap markers in `text`, in order.
pub(crate) fn find_gaps(text: &str) -> Vec<(usize, Gap)> {
    let mut gaps = Vec::new();
    let mut from = 0;
    while let Some(start) = text[from..].find(MARKER_OPEN).map(|at| from + at) {
        let rest = &text[start + MARKER_OPEN.len()..];
        let Some(close) = rest.find(MARKER_CLOSE) else { break };
        from = start + MARKER_OPEN.len() + close + MARKER_CLOSE.len();
        let body = &rest[..close];
        let Some((count, after)) = body.split_once(" characters") else { continue };
        let Ok(chars) = count.replace(',', "").parse::<usize>() else { continue };
        let range = after.trim_start_matches(',').trim().trim_end_matches(',');
        let lines = if let Some(one) = range.strip_prefix("line ") {
            one.parse().ok().map(|n| (n, n))
        } else if let Some(span) = range.strip_prefix("lines ") {
            span.split_once('-')
                .and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)))
        } else {
            None
        };
        gaps.push((start, Gap { chars, lines }));
    }
    gaps
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbered(n: usize) -> String {
        (1..=n).map(|i| format!("line {i:04} of the file\n")).collect()
    }

    #[test]
    fn text_that_fits_is_unchanged() {
        assert_eq!(excerpt("short\n", 500, Keep::Ends, &[], 3), "short\n");
    }

    #[test]
    fn keeps_the_requested_end_and_marks_the_gap() {
        let text = numbered(200);
        let end = excerpt(&text, 1000, Keep::End, &[], 3);
        assert!(end.chars().count() <= 1000, "{end}");
        assert!(end.starts_with("[... "), "{end}");
        assert!(end.ends_with("line 0200 of the file\n"), "{end}");
        let start = excerpt(&text, 1000, Keep::Start, &[], 3);
        assert!(start.starts_with("line 0001"), "{start}");
        assert!(start.trim_end().ends_with("left out ...]"), "{start}");
        let ends = excerpt(&text, 1000, Keep::Ends, &[], 3);
        assert!(ends.starts_with("line 0001") && ends.ends_with("line 0200 of the file\n"), "{ends}");
        let gaps = find_gaps(&ends);
        assert_eq!(gaps.len(), 1, "{ends}");
        let kept_lines = ends.lines().filter(|line| line.starts_with("line ")).count();
        let (_, gap) = &gaps[0];
        let (first, last) = gap.lines.expect("line range");
        assert_eq!(last - first + 1 + kept_lines, 200);
        assert_eq!(gap.chars, (last - first + 1) * "line 0001 of the file\n".len());
    }

    #[test]
    fn keeps_whole_lines_around_each_place() {
        let mut text = numbered(400);
        text = text.replace("line 0300 of the file", "def target(): line 0300");
        let cut = excerpt(&text, 1200, Keep::Ends, &[Around::Text("def target".into()), Around::Line(10)], 2);
        assert!(cut.chars().count() <= 1200, "{cut}");
        for kept in ["line 0298", "line 0299", "def target(): line 0300", "line 0301", "line 0302", "line 0008", "line 0012"] {
            assert!(cut.contains(kept), "{kept} missing: {cut}");
        }
        // The rest of the space widens the regions around the places.
        assert!(cut.contains("line 0305") && cut.contains("line 0295"), "{cut}");
        assert!(!cut.contains("line 0150"), "{cut}");
        assert!(!cut.contains("[excerpt:"), "{cut}");
    }

    #[test]
    fn says_when_no_place_matched() {
        let cut = excerpt(&numbered(300), 800, Keep::Ends, &[Around::Text("def missing".into())], 3);
        assert!(cut.starts_with("[excerpt: no line matches \"def missing\"]\n"), "{cut}");
        assert!(cut.chars().count() <= 800);
    }

    #[test]
    fn very_long_lines_are_cut_by_characters() {
        let text = "x".repeat(5000);
        let cut = excerpt(&text, 1000, Keep::Ends, &[], 3);
        assert!(cut.chars().count() <= 1000, "{}", cut.len());
        let gaps = find_gaps(&cut);
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].1.lines, None);
        assert_eq!(gaps[0].1.chars + cut.chars().filter(|c| *c == 'x').count(), 5000);
    }

    #[test]
    fn counts_characters_not_bytes() {
        let text = "é\n".repeat(1000);
        let cut = excerpt(&text, 400, Keep::Start, &[], 3);
        assert!(cut.chars().count() <= 400);
        assert!(cut.len() > 400, "multi-byte text keeps more than 400 bytes");
    }

    #[test]
    fn widens_mostly_downward_from_a_place() {
        let mut text = numbered(400);
        text = text.replace("line 0200 of the file", "def target(): line 0200");
        let cut = excerpt(&text, 2400, Keep::Ends, &[Around::Text("def target".into())], 0);
        let kept = |n: usize| cut.contains(&format!("line {n:04}"));
        let below = (201..400).take_while(|&n| kept(n)).count();
        let above = (1..200).rev().take_while(|&n| kept(n)).count();
        assert!(below >= 2 * above && above > 0, "below {below}, above {above}: {cut}");
    }

    #[test]
    fn a_name_matches_whole_words_only() {
        let text = format!("{}def run_all():\n{}def run(self):\n{}", numbered(100), numbered(100), numbered(100));
        let cut = excerpt(&text, 600, Keep::Ends, &[Around::Text("def run".into())], 1);
        assert!(cut.contains("def run(self):"), "{cut}");
        assert!(!cut.contains("def run_all"), "{cut}");
        assert!(contains_word("x = foo.bar(1)", "bar("));
        assert!(!contains_word("rebar(1)", "bar("));
    }

    #[test]
    fn warns_when_around_names_only_definition_keywords() {
        let warnings_for = |source: &str| {
            let program = crate::stone_ast::lower_source(source).expect("program parses");
            around_warnings(&program.statements)
        };
        let direct = warnings_for("def show(src):\n    return excerpt(src, 6000, around=[\"def \", \"class \"])\n");
        assert_eq!(direct.len(), 1, "{direct:?}");
        assert!(direct[0].contains("matches every definition"), "{direct:?}");
        // Passed through a helper function to around=.
        let helper = warnings_for(
            "def read_src(p, names):\n    return excerpt(read_text(p), 6000, around=names)\nx = read_src(\"a.py\", [\"def\", \"class\"])\n",
        );
        assert_eq!(helper.len(), 1, "{helper:?}");
        assert!(warnings_for("x = excerpt(\"t\", 600, around=[\"def _cstack\", \"class \"])\n").is_empty());
        assert!(warnings_for("kinds = [\"def\", \"class\"]\n").is_empty(), "no excerpt with around=");
    }
}
