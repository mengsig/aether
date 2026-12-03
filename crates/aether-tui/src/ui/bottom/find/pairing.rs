//! Which occurrences of a query a row's closed and open forms share.

use std::collections::{HashMap, VecDeque};

use super::Needle;

/// One hit in a row: its place among the occurrences of each drawn form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Hit {
    /// `None` when the closed row does not show it.
    pub shown: Option<usize>,
    /// `None` when the open row does not show it.
    pub whole: Option<usize>,
}

/// Where an occurrence stands: equal places are one occurrence in both forms.
#[derive(Debug, PartialEq, Eq, Hash)]
enum Place<'a> {
    /// On a line both forms draw alike: the open form's row, and the bytes in it.
    Line(usize, usize, usize),
    /// Between such lines, after that many of them: the whole words it lies in.
    Words(usize, &'a str),
}

/// How far a word reaches to either side of an occurrence, in characters:
/// a bound, so one long unbroken line costs no more than its length.
const WORD_REACH: usize = 48;

/// Equal lines tried as the start of a run: a line the open row repeats
/// without end must not make every closed line cost a walk of them all.
const RUN_STARTS: usize = 32;

/// Every hit of `needle` in a row drawn closed as `shown` and open as `whole`,
/// top to bottom; a hit both forms hold is one hit.
pub(super) fn hits(shown: &str, whole: &str, needle: &Needle) -> Vec<Hit> {
    let (in_shown, in_whole) = (needle.count(shown), needle.count(whole));
    if in_shown == 0 || in_whole == 0 {
        let closed = (0..in_shown).map(|at| Hit {
            shown: Some(at),
            whole: None,
        });
        let open = (0..in_whole).map(|at| Hit {
            shown: None,
            whole: Some(at),
        });
        return closed.chain(open).collect();
    }
    let closed: Vec<&str> = shown.split('\n').collect();
    let open: Vec<&str> = whole.split('\n').collect();
    let open_row = alike(&closed, &open);
    let mut drawn_closed = vec![false; open.len()];
    for row in open_row.iter().flatten() {
        drawn_closed[*row] = true;
    }
    let shown_at = places(&closed, |row| open_row[row], needle);
    let whole_at = places(&open, |row| drawn_closed[row].then_some(row), needle);
    debug_assert_eq!((shown_at.len(), whole_at.len()), (in_shown, in_whole));
    paired(&shown_at, &whole_at)
}

/// The hits of two forms whose occurrences stand at these places. Each
/// closed occurrence follows the open-only ones above its place.
fn paired(shown_at: &[Place<'_>], whole_at: &[Place<'_>]) -> Vec<Hit> {
    let mut waiting: HashMap<&Place<'_>, VecDeque<usize>> = HashMap::new();
    for (at, place) in whole_at.iter().enumerate() {
        waiting.entry(place).or_default().push_back(at);
    }
    let pairs: Vec<Option<usize>> = shown_at
        .iter()
        .map(|place| waiting.get_mut(place).and_then(VecDeque::pop_front))
        .collect();
    let mut taken = vec![false; whole_at.len()];
    for whole in pairs.iter().flatten() {
        debug_assert!(!taken[*whole], "an open occurrence pairs once");
        taken[*whole] = true;
    }
    let mut hits = Vec::with_capacity(shown_at.len().max(whole_at.len()));
    let mut above = 0;
    for (at, whole) in pairs.into_iter().enumerate() {
        let below = whole.map_or(above, |whole| whole.max(above));
        hits.extend((above..below).filter(|at| !taken[*at]).map(only_open));
        above = below;
        hits.push(Hit {
            shown: Some(at),
            whole,
        });
    }
    hits.extend(
        (above..whole_at.len())
            .filter(|at| !taken[*at])
            .map(only_open),
    );
    debug_assert!(hits.len() <= shown_at.len() + whole_at.len());
    hits
}

fn only_open(at: usize) -> Hit {
    Hit {
        shown: None,
        whole: Some(at),
    }
}

/// For each closed line, the open row that draws the same line. Lines pair
/// in order and by runs: the open rows a stretch of closed lines runs on in.
fn alike(closed: &[&str], open: &[&str]) -> Vec<Option<usize>> {
    let mut rows_of: HashMap<&str, Vec<usize>> = HashMap::new();
    for (row, &line) in open.iter().enumerate() {
        rows_of.entry(line).or_default().push(row);
    }
    let mut open_row = vec![None; closed.len()];
    let (mut at, mut next) = (0, 0);
    while at < closed.len() {
        let equal = rows_of
            .get(closed[at])
            .map(Vec::as_slice)
            .unwrap_or_default();
        let from = equal.partition_point(|row| *row < next);
        let run = longest_run(&closed[at..], open, &equal[from..]);
        let (row, len) = match run.or_else(|| cut_short(closed[at], open, next)) {
            Some(found) => found,
            None => {
                at += 1;
                continue;
            }
        };
        debug_assert!(len > 0 && row >= next && row + len <= open.len());
        for step in 0..len {
            open_row[at + step] = Some(row + step);
        }
        at += len;
        next = row + len;
    }
    debug_assert!(open_row.iter().flatten().is_sorted());
    open_row
}

/// Of the open rows equal to the first of `closed`, the one from which the
/// most lines run on alike, and how many. A run to the closed row's end is
/// its tail: of equals, the last; otherwise the first.
fn longest_run(closed: &[&str], open: &[&str], starts: &[usize]) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for &row in starts.iter().take(RUN_STARTS) {
        let same = closed
            .iter()
            .zip(&open[row..])
            .take_while(|(shown, whole)| shown == whole);
        let len = same.count();
        debug_assert!(len > 0, "a start equals the first closed line");
        let tail = len == closed.len();
        if best.is_none_or(|(_, most)| len > most || (len == most && tail)) {
            best = Some((row, len));
        }
    }
    best
}

/// The open row a closed line cut with an ellipsis starts: one row, the
/// same bytes up to the cut.
fn cut_short(line: &str, open: &[&str], next: usize) -> Option<(usize, usize)> {
    let kept = line.trim_end().strip_suffix('…')?.trim_end();
    if kept.trim_start().is_empty() {
        return None;
    }
    let row = open[next..]
        .iter()
        .position(|whole| whole.starts_with(kept))?;
    Some((next + row, 1))
}

/// The place of every occurrence in `lines`, in order; `open_row_of` gives
/// the open row of a line both forms draw.
fn places<'a>(
    lines: &[&'a str],
    open_row_of: impl Fn(usize) -> Option<usize>,
    needle: &Needle,
) -> Vec<Place<'a>> {
    let mut places = Vec::new();
    let mut alike_above = 0;
    for (row, &line) in lines.iter().enumerate() {
        let open_row = open_row_of(row);
        for (start, end) in needle.ranges(line) {
            places.push(match open_row {
                Some(open_row) => Place::Line(open_row, start, end),
                None => Place::Words(alike_above, words(line, start, end)),
            });
        }
        alike_above += usize::from(open_row.is_some());
    }
    places
}

/// The whole words an occurrence lies in, less the blanks it starts or ends
/// with: letters, digits and `_` run on, so quotes or brackets around it do not count.
fn words(line: &str, start: usize, end: usize) -> &str {
    debug_assert!(start <= end && end <= line.len());
    debug_assert!(line.is_char_boundary(start) && line.is_char_boundary(end));
    let hit = &line[start..end];
    let inner = hit.trim();
    if inner.is_empty() {
        return hit;
    }
    let from = start + (hit.len() - hit.trim_start().len());
    let to = from + inner.len();
    let in_word = |ch: &char| ch.is_alphanumeric() || *ch == '_';
    let before = line[..from]
        .chars()
        .rev()
        .take(WORD_REACH)
        .take_while(in_word);
    let after = line[to..].chars().take(WORD_REACH).take_while(in_word);
    let left = from - before.map(char::len_utf8).sum::<usize>();
    let right = to + after.map(char::len_utf8).sum::<usize>();
    &line[left..right]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(shown: Option<usize>, whole: Option<usize>) -> Hit {
        Hit { shown, whole }
    }

    fn of(shown: &str, whole: &str, query: &str) -> Vec<Hit> {
        hits(shown, whole, &Needle::new(query))
    }

    const CLOSED: &str = "-- Outcome · schedule nightly / build-42 ------\n| shipped";

    #[test]
    fn a_subject_the_closed_header_shows_is_one_hit_past_an_added_id() {
        let open = "-- Outcome · schedule nightly (sch_1) / build-42 --\n| shipped";
        assert_eq!(of(CLOSED, open, "build-42"), [hit(Some(0), Some(0))]);
        assert_eq!(of(CLOSED, open, " / build-42"), [hit(Some(0), Some(0))]);
        assert_eq!(of(CLOSED, open, "nightly"), [hit(Some(0), Some(0))]);
        assert_eq!(of(CLOSED, open, "sch_1"), [hit(None, Some(0))]);
        assert_eq!(of(CLOSED, open, "nightly (sch"), [hit(None, Some(0))]);
        assert_eq!(of(CLOSED, open, "nightly / b"), [hit(Some(0), None)]);
    }

    #[test]
    fn a_subject_the_open_header_cuts_pairs_with_the_row_that_gives_it_whole() {
        let open = "-- Outcome · schedule nightly (sch_… --\n\
                    | schedule nightly (sch_1) / build-42\n| shipped";
        assert_eq!(of(CLOSED, open, "build-42"), [hit(Some(0), Some(0))]);
        // The open row repeats what its cut header shows: the repeat is its own hit.
        assert_eq!(
            of(CLOSED, open, "nightly"),
            [hit(Some(0), Some(0)), hit(None, Some(1))]
        );
    }

    #[test]
    fn the_same_phrase_past_a_shared_line_is_another_hit() {
        let open = "-- Outcome · schedule nightly (sch_1) / build-42 --\n| shipped\n\
                    | memo: nightly / build-42";
        assert_eq!(
            of(CLOSED, open, "nightly / build-42"),
            [hit(Some(0), None), hit(None, Some(0))]
        );
        assert_eq!(
            of(CLOSED, open, "build-42"),
            [hit(Some(0), Some(0)), hit(None, Some(1))]
        );
    }

    #[test]
    fn lines_both_forms_draw_pair_by_their_place_and_hidden_ones_follow() {
        let shown = "ran ls\na.rs\nb.rs\n… +2 lines";
        let whole = "ran ls\na.rs\nb.rs\nc.rs\nd.rs";
        assert_eq!(
            of(shown, whole, ".rs"),
            [
                hit(Some(0), Some(0)),
                hit(Some(1), Some(1)),
                hit(None, Some(2)),
                hit(None, Some(3)),
            ]
        );
        assert_eq!(of(shown, whole, "lines"), [hit(Some(0), None)]);
    }

    #[test]
    fn quotes_only_the_open_command_draws_leave_one_hit() {
        let shown = "• Ran cargo test\n└ ok";
        let whole = "• Ran bash -lc 'cargo test'\n└ ok\n✓ exit 0";
        assert_eq!(of(shown, whole, "cargo test"), [hit(Some(0), Some(0))]);
        assert_eq!(of(shown, whole, "ran"), [hit(Some(0), Some(0))]);
        assert_eq!(of(shown, whole, "ok"), [hit(Some(0), Some(0))]);
    }

    #[test]
    fn a_line_cut_short_is_the_open_line_it_starts_and_parts_what_follows() {
        let shown = "-- Outcome · schedule nightly / build-42 ------\n| shipped shipped ship…";
        let whole = "-- Outcome · schedule nightly (sch_1) / build-42 --\n\
                     | shipped shipped shipped done\n\
                     | {\"memo\":\"see nightly / build-42 today\"}";
        assert_eq!(
            of(shown, whole, "nightly / build-42"),
            [hit(Some(0), None), hit(None, Some(0))]
        );
        assert_eq!(
            of(shown, whole, "shipped"),
            [
                hit(Some(0), Some(0)),
                hit(Some(1), Some(1)),
                hit(None, Some(2))
            ]
        );
        assert_eq!(of(shown, whole, "done"), [hit(None, Some(0))]);
    }

    #[test]
    fn a_tail_line_pairs_with_the_open_tail_not_an_equal_hidden_line() {
        let shown = "ran\n└ head\n  start\n  … +2 lines\n  repeat\n  lastA\n  lastB";
        let whole = "ran\n└ head\n  start\n  repeat\n  middle\n  repeat\n  lastA\n  lastB\n\
                     ✓ exit 0";
        assert_eq!(
            of(shown, whole, "repeat"),
            [hit(None, Some(0)), hit(Some(0), Some(1))]
        );
        assert_eq!(of(shown, whole, "start"), [hit(Some(0), Some(0))]);
    }

    #[test]
    fn a_word_reaches_a_bounded_way() {
        let line = "a".repeat(5_000);
        let word = words(&line, 2_500, 2_501);
        assert_eq!(word.len(), 2 * WORD_REACH + 1);
        // A lone `a` is not the long word's first letter: every one counts.
        assert_eq!(of("a", &line, "a").len(), 5_001);
        let whole = format!("{line} b");
        assert_eq!(of("a b", &whole, "b"), [hit(Some(0), Some(0))]);
    }

    #[test]
    fn words_keep_to_character_boundaries() {
        let line = "│ émoji — naïve café";
        let start = line.find("ï").expect("the letter");
        assert_eq!(words(line, start, start + "ï".len()), "naïve");
        let dash = line.find(" — ").expect("the dash");
        assert_eq!(words(line, dash, dash + " — ".len()), "—");
        assert_eq!(words("a  b", 1, 3), "  ");
    }
}
