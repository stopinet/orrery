//! Line diff (Myers' O(ND) algorithm, linear space) and the rows a diff view
//! shows, with long unchanged runs collapsed.
//!
//! Lines are interned to integers first, so comparing them is cheap; common
//! prefixes and suffixes are trimmed before the search. A few-thousand-line
//! YAML with a handful of changes diffs in well under a millisecond, and the
//! worst case (nothing in common) stays linear in memory.

use std::collections::HashMap;

/// One step of an edit script, with line indices into the old and new text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    /// The line is in both: `old` and `new` index.
    Equal(usize, usize),
    /// Only in the old text.
    Delete(usize),
    /// Only in the new text.
    Insert(usize),
}

/// The edit script turning `old` into `new`, in order. Within each changed
/// region, deletions come before insertions.
pub fn diff_lines<S: AsRef<str>>(old: &[S], new: &[S]) -> Vec<Edit> {
    fn intern<'a>(ids: &mut HashMap<&'a str, u32>, s: &'a str) -> u32 {
        let next = ids.len() as u32;
        *ids.entry(s).or_insert(next)
    }
    let mut ids: HashMap<&str, u32> = HashMap::new();
    let a: Vec<u32> = old.iter().map(|s| intern(&mut ids, s.as_ref())).collect();
    let b: Vec<u32> = new.iter().map(|s| intern(&mut ids, s.as_ref())).collect();
    let mut out = Vec::with_capacity(a.len().max(b.len()));
    diff_range(&a, &b, 0, 0, &mut out);
    group_changes(&mut out);
    out
}

/// Diffs `a` against `b`, whose first lines are `a0` and `b0` in the whole texts.
fn diff_range(a: &[u32], b: &[u32], a0: usize, b0: usize, out: &mut Vec<Edit>) {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    for i in 0..prefix {
        out.push(Edit::Equal(a0 + i, b0 + i));
    }
    let (a, b) = (&a[prefix..], &b[prefix..]);
    let (a0, b0) = (a0 + prefix, b0 + prefix);
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (am, bm) = (&a[..a.len() - suffix], &b[..b.len() - suffix]);
    if am.is_empty() {
        out.extend((0..bm.len()).map(|j| Edit::Insert(b0 + j)));
    } else if bm.is_empty() {
        out.extend((0..am.len()).map(|i| Edit::Delete(a0 + i)));
    } else {
        match bisect(am, bm) {
            Some((x, y)) => {
                diff_range(&am[..x], &bm[..y], a0, b0, out);
                diff_range(&am[x..], &bm[y..], a0 + x, b0 + y, out);
            }
            None => {
                out.extend((0..am.len()).map(|i| Edit::Delete(a0 + i)));
                out.extend((0..bm.len()).map(|j| Edit::Insert(b0 + j)));
            }
        }
    }
    let (ae, be) = (a0 + am.len(), b0 + bm.len());
    for i in 0..suffix {
        out.push(Edit::Equal(ae + i, be + i));
    }
}

/// Finds where the forward and backward searches of Myers' algorithm meet
/// (the middle snake) and returns that point, splitting the problem in two.
/// Both inputs are non-empty and differ in their first and last lines.
fn bisect(a: &[u32], b: &[u32]) -> Option<(usize, usize)> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max_d = (n + m + 1) / 2;
    let offset = max_d;
    let len = (2 * max_d + 2) as usize;
    let mut v1 = vec![-1isize; len];
    let mut v2 = vec![-1isize; len];
    v1[(offset + 1) as usize] = 0;
    v2[(offset + 1) as usize] = 0;
    let delta = n - m;
    // With an odd delta the forward path meets the reverse one, else the
    // reverse meets the forward one.
    let front = delta % 2 != 0;
    let (mut k1start, mut k1end, mut k2start, mut k2end) = (0, 0, 0, 0);
    for d in 0..max_d {
        let mut k1 = -d + k1start;
        while k1 <= d - k1end {
            let k1o = (offset + k1) as usize;
            let mut x1 = if k1 == -d || (k1 != d && v1[k1o - 1] < v1[k1o + 1]) {
                v1[k1o + 1]
            } else {
                v1[k1o - 1] + 1
            };
            let mut y1 = x1 - k1;
            while x1 < n && y1 < m && a[x1 as usize] == b[y1 as usize] {
                x1 += 1;
                y1 += 1;
            }
            v1[k1o] = x1;
            if x1 > n {
                k1end += 2;
            } else if y1 > m {
                k1start += 2;
            } else if front {
                let k2o = offset + delta - k1;
                if k2o >= 0 && (k2o as usize) < len && v2[k2o as usize] != -1 {
                    let x2 = n - v2[k2o as usize];
                    if x1 >= x2 {
                        return Some((x1 as usize, y1 as usize));
                    }
                }
            }
            k1 += 2;
        }
        let mut k2 = -d + k2start;
        while k2 <= d - k2end {
            let k2o = (offset + k2) as usize;
            let mut x2 = if k2 == -d || (k2 != d && v2[k2o - 1] < v2[k2o + 1]) {
                v2[k2o + 1]
            } else {
                v2[k2o - 1] + 1
            };
            let mut y2 = x2 - k2;
            while x2 < n && y2 < m && a[(n - x2 - 1) as usize] == b[(m - y2 - 1) as usize] {
                x2 += 1;
                y2 += 1;
            }
            v2[k2o] = x2;
            if x2 > n {
                k2end += 2;
            } else if y2 > m {
                k2start += 2;
            } else if !front {
                let k1o = offset + delta - k2;
                if k1o >= 0 && (k1o as usize) < len && v1[k1o as usize] != -1 {
                    let x1 = v1[k1o as usize];
                    let y1 = offset + x1 - k1o;
                    if x1 >= n - x2 {
                        return Some((x1 as usize, y1 as usize));
                    }
                }
            }
            k2 += 2;
        }
    }
    None
}

/// Puts deletions before insertions within each run of changes, so a changed
/// line reads as its old version followed by its new one.
fn group_changes(edits: &mut [Edit]) {
    let mut i = 0;
    while i < edits.len() {
        if matches!(edits[i], Edit::Equal(..)) {
            i += 1;
            continue;
        }
        let start = i;
        while i < edits.len() && !matches!(edits[i], Edit::Equal(..)) {
            i += 1;
        }
        // Stable: deletions keep their order, insertions theirs.
        edits[start..i].sort_by_key(|e| matches!(e, Edit::Insert(_)));
    }
}

/// How many lines differ: deleted plus inserted.
pub fn changed_lines(edits: &[Edit]) -> usize {
    edits
        .iter()
        .filter(|e| !matches!(e, Edit::Equal(..)))
        .count()
}

/// Runs of changed lines (a "change" in a summary: one edit, possibly
/// spanning several lines).
pub fn change_count(edits: &[Edit]) -> usize {
    let mut n = 0;
    let mut in_change = false;
    for e in edits {
        let changed = !matches!(e, Edit::Equal(..));
        if changed && !in_change {
            n += 1;
        }
        in_change = changed;
    }
    n
}

/// A row of a diff view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Line(Edit),
    /// `count` unchanged lines starting at old line `old` / new line `new`,
    /// not shown.
    Collapsed {
        old: usize,
        new: usize,
        count: usize,
    },
}

/// The rows of a diff view: every change with `context` unchanged lines
/// around it; longer unchanged runs become one [`Row::Collapsed`]. A run
/// whose collapsed row starts at an old line `expanded` accepts is shown in
/// full. Hiding fewer
/// than three lines saves nothing, so such runs are shown too.
pub fn rows(edits: &[Edit], context: usize, expanded: &dyn Fn(usize) -> bool) -> Vec<Row> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < edits.len() {
        let Edit::Equal(old, new) = edits[i] else {
            out.push(Row::Line(edits[i]));
            i += 1;
            continue;
        };
        let start = i;
        while i < edits.len() && matches!(edits[i], Edit::Equal(..)) {
            i += 1;
        }
        let run = &edits[start..i];
        // Context is kept only next to changes.
        let keep_before = if start == 0 { 0 } else { context };
        let keep_after = if i == edits.len() { 0 } else { context };
        let hidden = run.len().saturating_sub(keep_before + keep_after);
        if hidden < 3 || expanded(old + keep_before) {
            out.extend(run.iter().map(|e| Row::Line(*e)));
            continue;
        }
        out.extend(run[..keep_before].iter().map(|e| Row::Line(*e)));
        out.push(Row::Collapsed {
            old: old + keep_before,
            new: new + keep_before,
            count: hidden,
        });
        out.extend(run[run.len() - keep_after..].iter().map(|e| Row::Line(*e)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &str) -> Vec<&str> {
        s.lines().collect()
    }

    /// Replays the edit script and checks it turns `a` into `b`, visiting
    /// every line of both exactly once and in order.
    fn check(a: &[&str], b: &[&str], edits: &[Edit]) {
        let (mut i, mut j) = (0, 0);
        let mut rebuilt = Vec::new();
        for e in edits {
            match *e {
                Edit::Equal(x, y) => {
                    assert_eq!((x, y), (i, j), "out of order: {edits:?}");
                    assert_eq!(a[x], b[y]);
                    rebuilt.push(b[y]);
                    i += 1;
                    j += 1;
                }
                Edit::Delete(x) => {
                    assert_eq!(x, i, "out of order: {edits:?}");
                    i += 1;
                }
                Edit::Insert(y) => {
                    assert_eq!(y, j, "out of order: {edits:?}");
                    rebuilt.push(b[y]);
                    j += 1;
                }
            }
        }
        assert_eq!((i, j), (a.len(), b.len()));
        assert_eq!(rebuilt, b);
    }

    /// Length of the longest common subsequence (dynamic programming).
    fn lcs(a: &[&str], b: &[&str]) -> usize {
        let mut t = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                t[i][j] = if a[i] == b[j] {
                    t[i + 1][j + 1] + 1
                } else {
                    t[i + 1][j].max(t[i][j + 1])
                };
            }
        }
        t[0][0]
    }

    fn equal_count(edits: &[Edit]) -> usize {
        edits
            .iter()
            .filter(|e| matches!(e, Edit::Equal(..)))
            .count()
    }

    #[test]
    fn identical_texts_are_all_equal() {
        let a = lines("a\nb\nc");
        let e = diff_lines(&a, &a);
        assert_eq!(
            e,
            vec![Edit::Equal(0, 0), Edit::Equal(1, 1), Edit::Equal(2, 2)]
        );
        assert_eq!(change_count(&e), 0);
    }

    #[test]
    fn empty_sides_are_pure_inserts_or_deletes() {
        let a = lines("a\nb");
        let none: Vec<&str> = Vec::new();
        assert_eq!(
            diff_lines(&none, &a),
            vec![Edit::Insert(0), Edit::Insert(1)]
        );
        assert_eq!(
            diff_lines(&a, &none),
            vec![Edit::Delete(0), Edit::Delete(1)]
        );
        assert!(diff_lines(&none, &none).is_empty());
    }

    #[test]
    fn a_changed_line_reads_as_its_old_then_its_new_version() {
        let a = lines("kind: Deployment\nimage: web:1\nreplicas: 2");
        let b = lines("kind: Deployment\nimage: web:2\nreplicas: 2");
        let e = diff_lines(&a, &b);
        assert_eq!(
            e,
            vec![
                Edit::Equal(0, 0),
                Edit::Delete(1),
                Edit::Insert(1),
                Edit::Equal(2, 2)
            ]
        );
        assert_eq!(change_count(&e), 1);
        assert_eq!(changed_lines(&e), 2);
    }

    #[test]
    fn insertions_in_the_middle_keep_both_ends() {
        let a = lines("a\nb\nc\nd");
        let b = lines("a\nb\nx\ny\nc\nd");
        let e = diff_lines(&a, &b);
        check(&a, &b, &e);
        assert_eq!(equal_count(&e), 4);
        assert_eq!(change_count(&e), 1);
    }

    #[test]
    fn nothing_in_common_deletes_everything_then_inserts() {
        let a = lines("a\nb\nc");
        let b = lines("x\ny");
        let e = diff_lines(&a, &b);
        check(&a, &b, &e);
        assert_eq!(
            e,
            vec![
                Edit::Delete(0),
                Edit::Delete(1),
                Edit::Delete(2),
                Edit::Insert(0),
                Edit::Insert(1)
            ]
        );
    }

    #[test]
    fn edit_scripts_are_valid_and_minimal_on_random_texts() {
        // A small alphabet makes many repeated lines, the hard case.
        let mut seed = 7u64;
        let mut next = |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let words = ["a", "b", "c", "d", "e"];
        for _ in 0..500 {
            let la = next(14) as usize;
            let lb = next(14) as usize;
            let a: Vec<&str> = (0..la).map(|_| words[next(5) as usize]).collect();
            let b: Vec<&str> = (0..lb).map(|_| words[next(5) as usize]).collect();
            let e = diff_lines(&a, &b);
            check(&a, &b, &e);
            assert_eq!(equal_count(&e), lcs(&a, &b), "{a:?} → {b:?}: {e:?}");
        }
    }

    #[test]
    fn a_few_changes_in_thousands_of_lines_are_found_quickly() {
        let a: Vec<String> = (0..5000).map(|i| format!("  key{i}: value{i}")).collect();
        let mut b = a.clone();
        b[100] = "  key100: changed".into();
        b.insert(2500, "  added: yes".into());
        b.remove(4000);
        let started = std::time::Instant::now();
        let e = diff_lines(&a, &b);
        assert!(started.elapsed().as_millis() < 500);
        assert_eq!(change_count(&e), 3);
        assert_eq!(changed_lines(&e), 4);
    }

    #[test]
    fn thousands_of_lines_with_nothing_in_common_finish() {
        let a: Vec<String> = (0..3000).map(|i| format!("a{i}")).collect();
        let b: Vec<String> = (0..3000).map(|i| format!("b{i}")).collect();
        let e = diff_lines(&a, &b);
        assert_eq!(changed_lines(&e), 6000);
        assert_eq!(change_count(&e), 1);
    }

    #[test]
    fn long_unchanged_runs_collapse_with_context_around_changes() {
        let a: Vec<String> = (0..20).map(|i| format!("l{i}")).collect();
        let mut b = a.clone();
        b[10] = "changed".into();
        let e = diff_lines(&a, &b);
        let r = rows(&e, 2, &|_| false);
        assert_eq!(
            r,
            vec![
                Row::Collapsed {
                    old: 0,
                    new: 0,
                    count: 8
                },
                Row::Line(Edit::Equal(8, 8)),
                Row::Line(Edit::Equal(9, 9)),
                Row::Line(Edit::Delete(10)),
                Row::Line(Edit::Insert(10)),
                Row::Line(Edit::Equal(11, 11)),
                Row::Line(Edit::Equal(12, 12)),
                Row::Collapsed {
                    old: 13,
                    new: 13,
                    count: 7
                },
            ]
        );
    }

    #[test]
    fn short_unchanged_runs_and_expanded_runs_are_shown_in_full() {
        let a = lines("a\nb\nc\nd\ne\nf\ng");
        let b = lines("A\nb\nc\nd\ne\nf\nG");
        let e = diff_lines(&a, &b);
        // Five unchanged lines between the changes: 2 + 2 context, 1 hidden.
        let r = rows(&e, 2, &|_| false);
        assert!(r.iter().all(|r| matches!(r, Row::Line(_))));
        let a: Vec<String> = (0..20).map(|i| format!("l{i}")).collect();
        let mut b = a.clone();
        b[0] = "changed".into();
        let e = diff_lines(&a, &b);
        assert!(matches!(
            rows(&e, 2, &|_| false).last(),
            Some(Row::Collapsed {
                old: 3,
                count: 17,
                ..
            })
        ));
        // Its collapsed row starts at old line 3; expanded, it is shown.
        let r = rows(&e, 2, &|old| old == 3);
        assert_eq!(r.len(), 21);
    }

    #[test]
    fn identical_texts_collapse_to_one_row() {
        let a: Vec<String> = (0..10).map(|i| format!("l{i}")).collect();
        let e = diff_lines(&a, &a);
        assert_eq!(
            rows(&e, 3, &|_| false),
            vec![Row::Collapsed {
                old: 0,
                new: 0,
                count: 10
            }]
        );
    }
}
