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

/// Every hit of `needle` in a row drawn closed as `shown` and open as `whole`:
/// what the closed row shows first, then what only opening it shows.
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

/// The hits of two forms whose occurrences stand at these places, in order.
fn paired(shown_at: &[Place<'_>], whole_at: &[Place<'_>]) -> Vec<Hit> {
    let mut waiting: HashMap<&Place<'_>, VecDeque<usize>> = HashMap::new();
    for (at, place) in whole_at.iter().enumerate() {
        waiting.entry(place).or_default().push_back(at);
    }
    let mut taken = vec![false; whole_at.len()];
    let mut hits = Vec::with_capacity(shown_at.len().max(whole_at.len()));
    for (at, place) in shown_at.iter().enumerate() {
        let whole = waiting.get_mut(place).and_then(VecDeque::pop_front);
        if let Some(whole) = whole {
            debug_assert!(!taken[whole], "an open occurrence pairs once");
            taken[whole] = true;
        }
        hits.push(Hit {
            shown: Some(at),
            whole,
        });
    }
    let only_open = (0..whole_at.len()).filter(|at| !taken[*at]);
    hits.extend(only_open.map(|at| Hit {
        shown: None,
        whole: Some(at),
    }));
    debug_assert!(hits.len() <= shown_at.len() + whole_at.len());
    hits
}

/// For each closed line, the open row that draws the same line: equal text,
/// in the same order.
fn alike(closed: &[&str], open: &[&str]) -> Vec<Option<usize>> {
    let mut rows_of: HashMap<&str, Vec<usize>> = HashMap::new();
    for (row, &line) in open.iter().enumerate() {
        rows_of.entry(line).or_default().push(row);
    }
    let mut next = 0;
    let open_row: Vec<Option<usize>> = closed
        .iter()
        .map(|&line| {
            let rows = rows_of.get(line)?;
            let row = *rows.get(rows.partition_point(|row| *row < next))?;
            next = row + 1;
            Some(row)
        })
        .collect();
    debug_assert_eq!(open_row.len(), closed.len());
    debug_assert!(open_row.iter().flatten().is_sorted());
    open_row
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

/// The whole words an occurrence lies in, less the blanks it starts or ends with.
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
    let left = line[..from]
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map_or(0, |(at, ch)| at + ch.len_utf8());
    let right = line[to..]
        .find(char::is_whitespace)
        .map_or(line.len(), |at| to + at);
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
    fn words_keep_to_character_boundaries() {
        let line = "│ émoji — naïve café";
        let start = line.find("ï").expect("the letter");
        assert_eq!(words(line, start, start + "ï".len()), "naïve");
        let dash = line.find(" — ").expect("the dash");
        assert_eq!(words(line, dash, dash + " — ".len()), "—");
        assert_eq!(words("a  b", 1, 3), "  ");
    }
}
