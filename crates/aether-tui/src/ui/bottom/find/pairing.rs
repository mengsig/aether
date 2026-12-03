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
    /// On a line both forms draw: the open form's row, and the bytes in it.
    Line(usize, usize, usize),
    /// On a line the open rows from this one say in other words: the whole words it lies in.
    Words(usize, &'a str),
    /// In text only the closed row draws: no open occurrence is this one.
    Closed(usize),
}

/// How a closed line stands to the open rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kin {
    /// The open row draws it: its bytes before `cut` at the same place,
    /// those from `cut` on `shift` bytes further along.
    Same {
        row: usize,
        cut: usize,
        shift: usize,
    },
    /// The open rows from this one say it in other words.
    Like(usize),
    /// A marker for hidden lines, or a line no open row is left for.
    Apart,
}

/// A closed line and the open row that draws it whole at the same place.
fn same(row: usize) -> Kin {
    Kin::Same {
        row,
        cut: usize::MAX,
        shift: 0,
    }
}

/// How far a word reaches to either side of an occurrence, in characters:
/// a bound, so one long unbroken line costs no more than its length.
const WORD_REACH: usize = 48;

/// Word starts tried as the place a closed line drops text: a command
/// drops its shell wrapper right after the verb.
const SPLICE_STARTS: usize = 8;

/// Every hit of `needle` in a row drawn closed as `shown` and open as `whole`,
/// top to bottom; a hit both forms hold is one hit.
pub(super) fn hits(shown: &str, whole: &str, needle: &Needle) -> Vec<Hit> {
    let (in_shown, in_whole) = (needle.count(shown), needle.count(whole));
    if in_shown == 0 || in_whole == 0 {
        let closed = (0..in_shown).map(|at| Hit {
            shown: Some(at),
            whole: None,
        });
        return closed.chain((0..in_whole).map(only_open)).collect();
    }
    let closed: Vec<&str> = shown.split('\n').collect();
    let open: Vec<&str> = whole.split('\n').collect();
    let mut head_of: Vec<usize> = (0..open.len()).collect();
    let kin = kin(&closed, &open, &mut head_of);
    let shown_at = closed_places(&closed, &kin, needle);
    let whole_at = open_places(&open, &kin, &head_of, needle);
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

/// How each closed line stands to the open rows. A preview shows the first
/// and the last lines around its marker: lines above the last marker are
/// sought from the top, those below it from the bottom.
fn kin(closed: &[&str], open: &[&str], head_of: &mut [usize]) -> Vec<Kin> {
    debug_assert_eq!(head_of.len(), open.len());
    let Some(marker) = closed.iter().rposition(|line| hides_lines(line)) else {
        return walk(closed, open, Some(head_of));
    };
    let mut kin = walk(&closed[..marker], open, Some(head_of));
    let used = kin.iter().filter_map(|kin| kin.row()).max();
    let used = used.map_or(0, |row| row + 1);
    kin.push(Kin::Apart);
    let below: Vec<&str> = closed[marker + 1..].iter().rev().copied().collect();
    let rest: Vec<&str> = open[used..].iter().rev().copied().collect();
    let turned = walk(&below, &rest, None);
    let upright = |row: usize| open.len() - 1 - row;
    kin.extend(turned.into_iter().rev().map(|kin| kin.at(upright)));
    debug_assert_eq!(kin.len(), closed.len());
    kin
}

impl Kin {
    fn row(self) -> Option<usize> {
        match self {
            Kin::Same { row, .. } | Kin::Like(row) => Some(row),
            Kin::Apart => None,
        }
    }

    /// The same standing with its open row renumbered.
    fn at(self, renumber: impl Fn(usize) -> usize) -> Self {
        match self {
            Kin::Same { row, cut, shift } => Kin::Same {
                row: renumber(row),
                cut,
                shift,
            },
            Kin::Like(row) => Kin::Like(renumber(row)),
            Kin::Apart => Kin::Apart,
        }
    }
}

/// Closed lines against open rows, both in the order given. Equal lines
/// pair first, each with the nearest row; between them the lines left pair
/// one to one with the rows left. `head_of` takes the rows a cut row heads.
fn walk(closed: &[&str], open: &[&str], mut head_of: Option<&mut [usize]>) -> Vec<Kin> {
    let mut kin = drawn_alike(closed, open);
    let (mut at, mut open_from) = (0, 0);
    while at < closed.len() {
        if let Kin::Same { row, .. } = kin[at] {
            open_from = row + 1;
            at += 1;
            continue;
        }
        let stretch = kin[at..].iter().take_while(|kin| kin.row().is_none());
        let end = at + stretch.count();
        let open_to = kin.get(end).and_then(|kin| kin.row()).unwrap_or(open.len());
        debug_assert!(open_from <= open_to && open_to <= open.len());
        let mut heads = Vec::new();
        for row in open_from..open_to {
            // A row cut with an ellipsis is given whole on the row below it.
            let whole_of = heads.last().filter(|_| open[row - 1].contains('…'));
            match (whole_of, head_of.as_deref_mut()) {
                (Some(&head), Some(head_of)) if row > open_from => head_of[row] = head,
                _ => heads.push(row),
            }
        }
        let lines = (at..end).filter(|line| !hides_lines(closed[*line]));
        for (line, row) in lines.zip(heads) {
            kin[line] = match spliced(closed[line], open[row]) {
                Some((cut, shift)) => Kin::Same { row, cut, shift },
                None => Kin::Like(row),
            };
        }
        at = end;
    }
    kin
}

/// The closed lines an open row draws: equal text, or the row's start up to
/// an ellipsis. Each takes the nearest such row after the one before it.
fn drawn_alike(closed: &[&str], open: &[&str]) -> Vec<Kin> {
    let mut rows_of: HashMap<&str, Vec<usize>> = HashMap::new();
    for (row, &line) in open.iter().enumerate() {
        rows_of.entry(line).or_default().push(row);
    }
    let mut next = 0;
    let kin: Vec<Kin> = closed
        .iter()
        .map(|&line| {
            if hides_lines(line) {
                return Kin::Apart;
            }
            let equal = rows_of.get(line).map(Vec::as_slice).unwrap_or_default();
            let equal = equal.get(equal.partition_point(|row| *row < next)).copied();
            let Some(row) = equal.or_else(|| cut_short(line, open, next)) else {
                return Kin::Apart;
            };
            next = row + 1;
            same(row)
        })
        .collect();
    debug_assert_eq!(kin.len(), closed.len());
    debug_assert!(kin.iter().filter_map(|kin| kin.row()).is_sorted());
    kin
}

/// The marker a preview draws for the lines it hides: `… +34 lines`.
fn hides_lines(line: &str) -> bool {
    let Some(count) = line.trim_start().strip_prefix("… +") else {
        return false;
    };
    let digits = count.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && count[digits..].starts_with(" line")
}

/// The open row a closed line cut with an ellipsis starts: the same bytes
/// up to the cut.
fn cut_short(line: &str, open: &[&str], next: usize) -> Option<usize> {
    let kept = line.trim_end().strip_suffix('…')?.trim_end();
    if kept.trim_start().is_empty() {
        return None;
    }
    let row = open[next..]
        .iter()
        .position(|whole| whole.starts_with(kept))?;
    Some(next + row)
}

/// Where a closed line drops text the open row has, as a command drops its
/// shell wrapper: the byte the two part at, and how much further along the
/// open row holds the closed line's rest.
fn spliced(closed: &str, open: &str) -> Option<(usize, usize)> {
    let kept = closed.trim_end();
    let word_starts = kept.char_indices().filter(|&(at, ch)| {
        let after_blank = kept[..at]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace);
        after_blank && !ch.is_whitespace()
    });
    for (cut, _) in word_starts.take(SPLICE_STARTS) {
        if !open.starts_with(&kept[..cut]) {
            return None;
        }
        if let Some(shift) = open[cut..].rfind(&kept[cut..]) {
            debug_assert_eq!(open[cut + shift..][..kept.len() - cut], kept[cut..]);
            return Some((cut, shift));
        }
    }
    None
}

/// The place of every occurrence in the closed lines, in order.
fn closed_places<'a>(lines: &[&'a str], kin: &[Kin], needle: &Needle) -> Vec<Place<'a>> {
    debug_assert_eq!(lines.len(), kin.len());
    let mut places = Vec::new();
    for (&line, kin) in lines.iter().zip(kin) {
        for (start, end) in needle.ranges(line) {
            places.push(match *kin {
                Kin::Same { row, cut, .. } if end <= cut => Place::Line(row, start, end),
                Kin::Same { row, cut, shift } if start >= cut => {
                    Place::Line(row, start + shift, end + shift)
                }
                Kin::Like(row) => Place::Words(row, words(line, start, end)),
                Kin::Same { .. } | Kin::Apart => Place::Closed(places.len()),
            });
        }
    }
    places
}

/// The place of every occurrence in the open rows, in order; `head_of`
/// names the row a row gives whole.
fn open_places<'a>(
    rows: &[&'a str],
    kin: &[Kin],
    head_of: &[usize],
    needle: &Needle,
) -> Vec<Place<'a>> {
    debug_assert_eq!(rows.len(), head_of.len());
    let mut drawn_closed = vec![false; rows.len()];
    for kin in kin {
        if let Kin::Same { row, .. } = *kin {
            drawn_closed[row] = true;
        }
    }
    let mut places = Vec::new();
    for (row, &line) in rows.iter().enumerate() {
        for (start, end) in needle.ranges(line) {
            places.push(if drawn_closed[row] {
                Place::Line(row, start, end)
            } else {
                Place::Words(head_of[row], words(line, start, end))
            });
        }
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

    const MARKER: &str = "  … +2 lines (ctrl+t to view)";

    #[test]
    fn a_tail_line_is_the_last_of_any_number_of_equal_lines() {
        let retries = "  retrying\n".repeat(35);
        let shown =
            "ran\n└ head\n  start\n  … +34 lines (ctrl+t to view)\n  retrying\n  done\n  ok";
        let whole = format!("ran\n└ head\n  start\n{retries}  done\n  ok\n✓ exit 0");
        let found = of(shown, &whole, "retrying");
        assert_eq!(found.len(), 35);
        let hidden = found[..34].iter().enumerate();
        assert!(
            hidden
                .clone()
                .all(|(at, found)| *found == hit(None, Some(at)))
        );
        assert_eq!(found[34], hit(Some(0), Some(34)));
    }

    #[test]
    fn rows_after_the_output_leave_the_tail_lines_their_place() {
        let shown =
            format!("ran\n└ head\n  start\n{MARKER}\n  retry\n  retry\n  retry\n  saved out.log");
        let retries = "  retry\n".repeat(5);
        let tail = [
            hit(None, Some(0)),
            hit(None, Some(1)),
            hit(Some(0), Some(2)),
            hit(Some(1), Some(3)),
            hit(Some(2), Some(4)),
        ];
        for artifact in ["  saved out.log", "  saved out.log (2.1 kB)"] {
            let whole = format!("ran\n└ head\n  start\n{retries}✓ exit 0\n{artifact}");
            assert_eq!(of(&shown, &whole, "retry"), tail, "{artifact}");
            assert_eq!(of(&shown, &whole, "out.log"), [hit(Some(0), Some(0))]);
        }
    }

    #[test]
    fn a_cut_tail_line_is_the_open_line_at_its_place_not_an_equal_start_above() {
        let record = format!("snapshot {}", "x".repeat(60));
        let shown = format!("ran\n└ head\n  start\n{MARKER}\n  {record}…\n  done\n  ok");
        let whole = format!(
            "ran\n└ head\n  start\n  {record} first\n  middle\n  {record} second\n  done\n  ok\n\
             ✓ exit 0"
        );
        assert_eq!(
            of(&shown, &whole, "snapshot"),
            [hit(None, Some(0)), hit(Some(0), Some(1))]
        );
        assert_eq!(of(&shown, &whole, "second"), [hit(None, Some(0))]);
        assert_eq!(of(&shown, &whole, "first"), [hit(None, Some(0))]);
    }

    #[test]
    fn a_word_of_the_inner_command_is_not_the_shell_wrappers() {
        let shown = "• Ran echo /usr/bin/env foo\n└ ok";
        let whole = "• Ran /usr/bin/zsh -lc 'echo /usr/bin/env foo'\n└ ok\n✓ exit 0";
        assert_eq!(
            of(shown, whole, "bin"),
            [hit(None, Some(0)), hit(Some(0), Some(1))]
        );
        assert_eq!(of(shown, whole, "ran"), [hit(Some(0), Some(0))]);
        assert_eq!(of(shown, whole, "zsh"), [hit(None, Some(0))]);
    }

    #[test]
    fn a_word_of_the_hidden_lines_marker_is_no_hidden_lines_word() {
        let shown = format!("ran ls\n└ a\n  b\n{MARKER}\n  e\n  f\n  g");
        let whole = "ran ls\n└ a\n  b\n  lines.txt\n  d\n  e\n  f\n  g\n✓ exit 0";
        assert_eq!(
            of(&shown, whole, "lines"),
            [hit(Some(0), None), hit(None, Some(0))]
        );
    }

    #[test]
    fn a_header_phrase_is_not_the_same_phrase_in_a_row_below() {
        let shown = "╌╌ Outcome · schedule nightly / build-42 ╌╌╌╌╌╌╌╌╌╌";
        let whole = "╌╌ Outcome · schedule nightly (sch_1) / build-42 ╌╌\n\
                     │ {\"memo\":\"nightly / build-42\"}";
        assert_eq!(
            of(shown, whole, "nightly / build-42"),
            [hit(Some(0), None), hit(None, Some(0))]
        );
        assert_eq!(
            of(shown, whole, "build-42"),
            [hit(Some(0), Some(0)), hit(None, Some(1))]
        );
    }

    #[test]
    fn a_word_reaches_a_bounded_way() {
        let line = "a".repeat(5_000);
        let word = words(&line, 2_500, 2_501);
        assert_eq!(word.len(), 2 * WORD_REACH + 1);
        // The closed line is the end of the open one: its `a` is the last.
        assert_eq!(of("a", &line, "a").len(), 5_000);
        assert_eq!(of("a c", &line, "a").len(), 5_001);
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
