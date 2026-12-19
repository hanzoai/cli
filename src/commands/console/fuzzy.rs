//! Fuzzy matching for every list, the palette and the dropdowns. A word matches a
//! text when its characters appear in the text in order; the best placement wins.
//! Runs of consecutive characters, characters that start a word and an early start
//! score higher; a gap costs a little, so `gw` finds `gateway` before `agent-view`.
//! Lowercase matches any case, a word with a capital in it matches exactly.

/// Where a word landed in a text and how well.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub score: i32,
    /// Character positions in the text, ascending.
    pub at: Vec<usize>,
}

const BASE: i32 = 16;
const CONSECUTIVE: i32 = 14;
const BOUNDARY: i32 = 12;
const FIRST: i32 = 8;
const GAP_OPEN: i32 = 4;
const GAP_MORE: i32 = 1;
const LEAD_MAX: i32 = 5;
/// What a later field costs against an earlier one: the name outranks its status.
const FIELD: i32 = 2;
const NONE: i32 = i32::MIN / 2;

fn fold(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

fn boundary(text: &[char], j: usize) -> i32 {
    if j == 0 {
        return BOUNDARY + FIRST;
    }
    let (before, c) = (text[j - 1], text[j]);
    if !before.is_alphanumeric() {
        BOUNDARY
    } else if before.is_lowercase() && c.is_uppercase() {
        BOUNDARY - 2
    } else {
        0
    }
}

/// The best placement of `word` in `text`, or `None` when it does not fit.
pub fn find(word: &str, text: &str) -> Option<Hit> {
    let p: Vec<char> = word.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (m, n) = (p.len(), t.len());
    if m == 0 {
        return Some(Hit {
            score: 0,
            at: Vec::new(),
        });
    }
    if m > n {
        return None;
    }
    let exact = p.iter().any(|c| c.is_uppercase());
    let same = |a: char, b: char| if exact { a == b } else { fold(a) == fold(b) };

    // cur[j]: the best score with the word's i-th character on text position j.
    let mut cur = vec![NONE; n];
    let mut from = vec![vec![usize::MAX; n]; m];
    for (j, slot) in cur.iter_mut().enumerate() {
        if same(p[0], t[j]) {
            *slot = BASE + boundary(&t, j) - (j as i32).min(LEAD_MAX);
        }
    }
    for i in 1..m {
        let prev = std::mem::replace(&mut cur, vec![NONE; n]);
        // The best earlier cell a gap away, as `score + k * GAP_MORE`, and where it was.
        let mut gap = NONE;
        let mut gap_at = usize::MAX;
        for j in 0..n {
            if j >= 2 && prev[j - 2] > NONE {
                let v = prev[j - 2] + (j as i32 - 2) * GAP_MORE;
                if v > gap {
                    gap = v;
                    gap_at = j - 2;
                }
            }
            if !same(p[i], t[j]) {
                continue;
            }
            let (mut best, mut at) = (NONE, usize::MAX);
            if j >= 1 && prev[j - 1] > NONE {
                best = prev[j - 1] + CONSECUTIVE;
                at = j - 1;
            }
            if gap > NONE {
                let jump = gap - GAP_OPEN - (j as i32 - 2) * GAP_MORE;
                if jump > best {
                    best = jump;
                    at = gap_at;
                }
            }
            if best > NONE {
                cur[j] = best + BASE + boundary(&t, j);
                from[i][j] = at;
            }
        }
    }
    let (mut j, score) = cur
        .iter()
        .enumerate()
        .filter(|(_, s)| **s > NONE)
        .max_by_key(|(j, s)| (**s, std::cmp::Reverse(*j)))
        .map(|(j, s)| (j, *s))?;
    let mut at = vec![0; m];
    for i in (0..m).rev() {
        at[i] = j;
        if i > 0 {
            j = from[i][j];
        }
    }
    Some(Hit { score, at })
}

/// What a person typed: words that must each match.
#[derive(Debug, Clone, Default)]
pub struct Query {
    words: Vec<String>,
}

impl Query {
    pub fn new(text: &str) -> Query {
        Query {
            words: text.split_whitespace().map(str::to_string).collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    pub fn words(&self) -> &[String] {
        &self.words
    }

    /// How well the query fits a row whose searchable text is `fields`, the most
    /// telling first; `None` when a word fits none of them.
    pub fn score(&self, fields: &[&str]) -> Option<i32> {
        let mut total = 0;
        for w in &self.words {
            total += fields
                .iter()
                .enumerate()
                .filter_map(|(i, f)| find(w, f).map(|h| h.score - FIELD * i as i32))
                .max()?;
        }
        Some(total)
    }

    /// The characters of one field the query matched, for drawing them bright.
    pub fn marks(&self, field: &str) -> Vec<usize> {
        let mut at: Vec<usize> = self
            .words
            .iter()
            .filter_map(|w| find(w, field))
            .flat_map(|h| h.at)
            .collect();
        at.sort_unstable();
        at.dedup();
        at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(q: &str, text: &str) -> Option<i32> {
        Query::new(q).score(&[text])
    }

    fn best<'a>(q: &str, texts: &[&'a str]) -> Vec<&'a str> {
        let mut ranked: Vec<(i32, usize)> = texts
            .iter()
            .enumerate()
            .filter_map(|(i, t)| score(q, t).map(|s| (s, i)))
            .collect();
        ranked.sort_by_key(|&(s, i)| (std::cmp::Reverse(s), i));
        ranked.into_iter().map(|(_, i)| texts[i]).collect()
    }

    #[test]
    fn characters_must_appear_in_order() {
        assert!(find("gwy", "gateway").is_some());
        assert!(find("gyw", "gateway").is_none());
        assert!(find("zzz", "gateway").is_none());
        assert!(find("gatewayx", "gateway").is_none());
        assert_eq!(find("", "anything").unwrap().at, Vec::<usize>::new());
    }

    #[test]
    fn positions_name_the_characters_that_matched() {
        let h = find("gw", "gateway").unwrap();
        assert_eq!(h.at, vec![0, 4]);
        let h = find("sql", "hanzo-sql-0").unwrap();
        assert_eq!(h.at, vec![6, 7, 8]);
        // Given the choice it takes the run over the scattered letters.
        let h = find("sql", "xsxqxlx xsqlx").unwrap();
        assert_eq!(h.at, vec![9, 10, 11]);
    }

    #[test]
    fn smartcase_lowercase_is_free_a_capital_is_exact() {
        assert!(find("gate", "GATEWAY").is_some());
        assert!(find("Gate", "GATEWAY").is_none());
        assert!(find("GATE", "GATEWAY").is_some());
        assert!(find("Gate", "my-Gateway").is_some());
    }

    #[test]
    fn an_exact_prefix_beats_a_word_start_beats_the_middle() {
        let got = best("gate", &["agate-1", "hanzo/gateway-1", "gateway", "navigate"]);
        assert_eq!(got[0], "gateway", "{got:?}");
        assert_eq!(got[1], "hanzo/gateway-1", "{got:?}");
        assert_eq!(got.last(), Some(&"navigate"), "{got:?}");
    }

    #[test]
    fn a_run_beats_scattered_letters() {
        let got = best("sql", &["xsxqxlx", "xsqlx"]);
        assert_eq!(got, ["xsqlx", "xsxqxlx"]);
    }

    #[test]
    fn initials_of_words_find_the_name() {
        let got = best("hgw", &["hxxxgxxxwxxx", "hanzo-gateway", "unrelated"]);
        assert_eq!(got, ["hanzo-gateway", "hxxxgxxxwxxx"]);
    }

    #[test]
    fn every_word_must_match_and_the_name_outranks_the_status() {
        let q = Query::new("gate run");
        assert!(q.score(&["gateway-1", "Running"]).is_some());
        assert!(q.score(&["gateway-1", "Pending"]).is_none());
        let by_name = Query::new("run").score(&["running-job", "Pending"]).unwrap();
        let by_status = Query::new("run").score(&["gateway", "Running"]).unwrap();
        assert!(by_name > by_status);
    }

    #[test]
    fn marks_are_the_union_of_every_words_characters() {
        let q = Query::new("hz gw");
        assert_eq!(q.marks("hanzo-gateway"), vec![0, 3, 6, 10]);
        assert!(q.marks("other").is_empty());
    }

    #[test]
    fn an_empty_query_matches_everything_with_nothing_marked() {
        let q = Query::new("   ");
        assert!(q.is_empty());
        assert_eq!(q.score(&["anything"]), Some(0));
        assert!(q.marks("anything").is_empty());
    }

    #[test]
    fn long_texts_stay_cheap() {
        let text = "a-".repeat(2000);
        assert!(find("aaaa", &text).is_some());
        assert!(find("b", &text).is_none());
    }
}
