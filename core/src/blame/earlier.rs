//! Which line of the old version a changed line used to be.

use std::collections::HashMap;

use similar::{capture_diff_slices, Algorithm, DiffOp};

use super::{Match, Segment};

/// How much of two lines must be the same for one to be the other's earlier
/// self, of 1.
const ALIKE: f64 = 0.5;
/// Old lines compared with each new one, around the same place.
const COMPARED: usize = 100;
/// Bytes compared of each line.
const COMPARED_BYTES: usize = 1000;
/// Text a line needs, spaces aside, to be told by itself: one that sits inside
/// a longer line, or that turns up elsewhere in the file.
const TELLING: usize = 12;

fn split(bytes: &[u8]) -> Vec<&[u8]> {
    bytes
        .split_inclusive(|b| *b == b'\n')
        .map(<[u8]>::trim_ascii)
        .collect()
}

/// The lines of `bytes` that `segments` cover, once each, in order.
pub(super) fn texts(bytes: &[u8], segments: &[Segment]) -> Vec<(usize, String)> {
    let mut numbers: Vec<usize> = segments.iter().flat_map(|s| s.at..s.at + s.len).collect();
    numbers.sort_unstable();
    numbers.dedup();
    let mut lines = bytes.split_inclusive(|b| *b == b'\n').enumerate();
    numbers
        .into_iter()
        .filter_map(|number| {
            let (_, line) = lines.find(|(at, _)| *at == number)?;
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            Some((number, String::from_utf8_lossy(line).into_owned()))
        })
        .collect()
}

/// Move each line of `segments`, all of them outside `matches`, to the line of
/// `old` it replaced. The second list has the ones that replaced none.
pub(super) fn lines(
    segments: &[Segment],
    matches: &[Match],
    old: &[u8],
    new: &[u8],
) -> (Vec<Segment>, Vec<Segment>) {
    let (mut found, mut rest) = (Vec::new(), Vec::new());
    if segments.is_empty() {
        return (found, rest);
    }
    let (old, new) = (split(old), split(new));
    let mut removed: Option<HashMap<&[u8], usize>> = None;
    for segment in segments {
        for offset in 0..segment.len {
            let mut line = Segment {
                start: segment.start + offset,
                at: segment.at + offset,
                len: 1,
            };
            let text = new[line.at];
            let at = same_place(matches, line.at, old.len(), new.len(), &old, text).or_else(|| {
                let removed = removed.get_or_insert_with(|| outside(matches, &old));
                telling(text).then(|| removed.get(text).copied()).flatten()
            });
            match at {
                Some(at) => {
                    line.at = at;
                    found.push(line);
                }
                None => rest.push(line),
            }
        }
    }
    (found, rest)
}

/// Lines on either side that say whether a line was moved along with them.
const AROUND: isize = 3;

fn telling(line: &[u8]) -> bool {
    line.len() >= TELLING
}

/// Whether [`elsewhere`] could find any of `segments`.
pub(super) fn can_be_found_elsewhere(segments: &[Segment], new: &[u8]) -> bool {
    let new = split(new);
    segments
        .iter()
        .any(|s| new[s.at..s.at + s.len].iter().any(|line| telling(line)))
}

/// Find lines of `segments` in other files. One counts as found where the
/// lines around it are the same too, at least two with itself. Returns the
/// index of each file in `sources` with the lines found there.
pub(super) fn elsewhere(
    segments: &[Segment],
    new: &[u8],
    sources: &[&[u8]],
) -> Vec<(usize, Vec<Segment>)> {
    let new = split(new);
    let sources: Vec<Vec<&[u8]>> = sources.iter().map(|text| split(text)).collect();
    let near = |lines: &[&[u8]], at: usize, by: isize| -> Option<usize> {
        at.checked_add_signed(by).filter(|at| *at < lines.len())
    };
    // Where each line in or around the segments is in the sources.
    let mut places: HashMap<&[u8], Vec<(usize, usize)>> = HashMap::new();
    for segment in segments {
        let from = segment.at.saturating_sub(AROUND as usize);
        for line in new
            .iter()
            .skip(from)
            .take(segment.len + 2 * AROUND as usize)
        {
            if telling(line) {
                places.entry(*line).or_default();
            }
        }
    }
    for (source, lines) in sources.iter().enumerate() {
        for (at, line) in lines.iter().enumerate() {
            if let Some(places) = places.get_mut(line) {
                places.push((source, at));
            }
        }
    }
    let mut found: Vec<(usize, Vec<Segment>)> = Vec::new();
    for segment in segments {
        for offset in 0..segment.len {
            let at = segment.at + offset;
            if !telling(new[at]) {
                continue;
            }
            // How many lines around agree on each place.
            let mut votes: HashMap<(usize, usize), usize> = HashMap::new();
            for by in -AROUND..=AROUND {
                let Some(places) = near(&new, at, by).and_then(|at| places.get(new[at])) else {
                    continue;
                };
                for (source, place) in places {
                    if let Some(place) = near(&sources[*source], *place, -by) {
                        *votes.entry((*source, place)).or_default() += 1;
                    }
                }
            }
            let line = tokens(new[at]);
            let best = votes
                .into_iter()
                .filter(|((source, place), votes)| {
                    *votes >= 2 && alike(&line, &tokens(sources[*source][*place])) >= ALIKE
                })
                .max_by_key(|(place, votes)| (*votes, std::cmp::Reverse(*place)));
            let Some(((source, place), _)) = best else {
                continue;
            };
            let line = Segment {
                start: segment.start + offset,
                at: place,
                len: 1,
            };
            match found.iter_mut().find(|(known, _)| *known == source) {
                Some((_, lines)) => lines.push(line),
                None => found.push((source, vec![line])),
            }
        }
    }
    found
}

/// The ones of `segments`, lines of `old`, that `new` has fewer of.
pub(super) fn taken_out(segments: Vec<Segment>, old: &[u8], new: Option<&[u8]>) -> Vec<Segment> {
    let (old, new) = (split(old), split(new.unwrap_or_default()));
    segments
        .into_iter()
        .filter(|segment| {
            let count = |lines: &[&[u8]]| lines.iter().filter(|l| **l == old[segment.at]).count();
            count(&new) < count(&old)
        })
        .collect()
}

/// The lines `matches` leave out of `old`.
fn outside<'a>(matches: &[Match], old: &[&'a [u8]]) -> HashMap<&'a [u8], usize> {
    let mut lines = HashMap::new();
    let mut start = 0;
    for (from, to) in matches
        .iter()
        .map(|m| (m.old, m.old + m.len))
        .chain([(old.len(), old.len())])
    {
        for (at, line) in old.iter().enumerate().take(from).skip(start) {
            lines.entry(*line).or_insert(at);
        }
        start = to;
    }
    lines
}

/// The line most like `text`, new line `at`, among the old ones that were
/// between the same two unchanged lines.
fn same_place(
    matches: &[Match],
    at: usize,
    old_len: usize,
    new_len: usize,
    old: &[&[u8]],
    text: &[u8],
) -> Option<usize> {
    let tokens = tokens(text);
    if !tokens
        .iter()
        .any(|t| t[0].is_ascii_alphanumeric() || !t[0].is_ascii())
    {
        return None;
    }
    let after = matches.partition_point(|m| m.new <= at);
    let (old_start, new_start) = match after.checked_sub(1) {
        Some(before) => {
            let m = matches[before];
            (m.old + m.len, m.new + m.len)
        }
        None => (0, 0),
    };
    let (old_end, new_end) = matches
        .get(after)
        .map_or((old_len, new_len), |m| (m.old, m.new));
    // As far down the old lines as it is down the new ones.
    let expected =
        old_start + (at - new_start) * (old_end - old_start) / (new_end - new_start).max(1);
    let from = expected.saturating_sub(COMPARED / 2).max(old_start);
    (from..old_end.min(from + COMPARED))
        .filter_map(|candidate| {
            let alike = alike(&tokens, &self::tokens(old[candidate]));
            (alike >= ALIKE).then_some((candidate, alike))
        })
        .max_by(|(a, x), (b, y)| {
            x.total_cmp(y)
                .then_with(|| b.abs_diff(expected).cmp(&a.abs_diff(expected)))
        })
        .map(|(candidate, _)| candidate)
}

/// Words, and every other visible character by itself.
fn tokens(line: &[u8]) -> Vec<&[u8]> {
    let word = |b: u8| b.is_ascii_alphanumeric() || !b.is_ascii();
    let mut rest = &line[..line.len().min(COMPARED_BYTES)];
    let mut out = Vec::new();
    while let Some(first) = rest.first() {
        let len = match word(*first) {
            true => rest.iter().take_while(|b| word(**b)).count(),
            false => 1,
        };
        let (token, after) = rest.split_at(len);
        if !first.is_ascii_whitespace() {
            out.push(token);
        }
        rest = after;
    }
    out
}

/// How much of the text of two lines is the same, from 0 to 1. A line that
/// went whole into a longer one, or came out of it, counts as half alike.
fn alike(a: &[&[u8]], b: &[&[u8]]) -> f64 {
    let size = |tokens: &[&[u8]]| tokens.iter().map(|t| t.len()).sum::<usize>();
    let (a_size, b_size) = (size(a), size(b));
    let smaller = a_size.min(b_size);
    if smaller == 0 || (smaller < TELLING && 2 * smaller < (a_size + b_size) / 2) {
        return 0.0;
    }
    let shared: usize = capture_diff_slices(Algorithm::Myers, a, b)
        .into_iter()
        .map(|op| match op {
            DiffOp::Equal { old_index, len, .. } => size(&a[old_index..old_index + len]),
            _ => 0,
        })
        .sum();
    let ratio = 2.0 * shared as f64 / (a_size + b_size) as f64;
    if smaller >= TELLING && shared * 10 >= smaller * 9 {
        return ratio.max(ALIKE);
    }
    ratio
}
