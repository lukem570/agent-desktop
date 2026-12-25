//! Finding given text among recognized text, in spite of recognition errors.

use crate::{Line, Rect};

#[derive(Clone, Debug, PartialEq)]
pub struct TextMatch {
    /// The recognized text.
    pub text: String,
    pub rect: Rect,
    /// False if letters differ that do not look alike.
    pub exact: bool,
}

/// Finds `query` in `lines`, without regard to case, spaces and letters that look
/// alike. Returns only the best kind of match: a whole line, whole words, a part of a
/// word, or text with a few wrong letters.
pub fn find_text(lines: &[Line], query: &str) -> Vec<TextMatch> {
    let digits = digits(query);
    let query = simplify(query);
    if query.is_empty() {
        return Vec::new();
    }
    let mut best = u32::MAX;
    let mut matches: Vec<TextMatch> = Vec::new();
    for line in lines {
        let mut found: Vec<(u32, TextMatch)> = Vec::new();
        for start in 0..line.words.len() {
            for end in start + 1..=line.words.len() {
                let part = Line { words: line.words[start..end].to_vec() };
                let whole = end - start == line.words.len();
                let text = part.text();
                let Some(rank) = rank(&simplify(&text), &query, whole, end - start) else {
                    continue;
                };
                // "Page 2" is not a misread "Page 1".
                let exact = rank < SIMILAR;
                if exact || self::digits(&text) == digits {
                    found.push((rank, TextMatch { text, rect: part.rect(), exact }));
                }
            }
        }
        found.sort_by_key(|(rank, found)| (*rank, found.rect.width));
        for (rank, found) in found {
            if rank < best {
                best = rank;
                matches.clear();
            }
            let is_new = matches.iter().all(|other| other.rect.intersection(found.rect).is_none());
            if rank == best && is_new {
                matches.push(found);
            }
        }
    }
    matches
}

/// The rank of text with a few wrong letters.
const SIMILAR: u32 = 3;

fn rank(text: &str, query: &str, whole_line: bool, words: usize) -> Option<u32> {
    if text == query {
        return Some(if whole_line { 0 } else { 1 });
    }
    if words == 1 && text.contains(query) {
        return Some(2);
    }
    // One wrong letter in five, but none in short words: "Yes" is not "Yet".
    let allowed = query.chars().count() / 5;
    (allowed > 0 && distance(text, query) <= allowed).then_some(SIMILAR)
}

fn digits(text: &str) -> String {
    text.chars().filter(char::is_ascii_digit).collect()
}

/// Removes what recognition often gets wrong.
fn simplify(text: &str) -> String {
    let simplified = text.to_lowercase().replace('…', "...");
    let letters = simplified.chars().filter(|c| !c.is_whitespace() && *c != '.' && *c != '_');
    let simplified: String = letters
        .map(|c| match c {
            '0' => 'o',
            '1' | 'i' | '|' | '!' => 'l',
            '’' | '‘' | '`' => '\'',
            '—' | '–' => '-',
            c => c,
        })
        .collect();
    if simplified.is_empty() { text.trim().to_owned() } else { simplified }
}

/// The number of letters to insert, delete or replace to turn `a` into `b`.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, a) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, b) in b.iter().enumerate() {
            let replaced = diagonal + (a != *b) as usize;
            diagonal = row[j + 1];
            row[j + 1] = replaced.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::tests_support::line;

    fn find(texts: &[&str], query: &str) -> Vec<String> {
        let lines: Vec<_> = texts.iter().enumerate().map(|(i, t)| line(t, i as i32 * 30)).collect();
        find_text(&lines, query).into_iter().map(|found| found.text).collect()
    }

    #[test]
    fn better_kinds_of_match_win() {
        let texts = ["Save As...", "Save", "Autosaved"];
        assert_eq!(find(&texts, "save"), ["Save"]);
        assert_eq!(find(&texts, "As…"), ["As..."]);
        assert_eq!(find(&texts, "auto"), ["Autosaved"]);
        assert_eq!(find(&["Yes", "Yes"], "Yes").len(), 2);
        assert!(find(&texts, "Load").is_empty());
        assert!(find(&texts, " ").is_empty());
    }

    #[test]
    fn recognition_errors_are_accepted() {
        assert_eq!(find(&["0K"], "OK"), ["0K"]);
        assert_eq!(find(&["player 01"], "player_01"), ["player 01"]);
        assert_eq!(find(&["Invemtory"], "Inventory"), ["Invemtory"]);
        assert!(find(&["Yet"], "Yes").is_empty());
        assert!(find(&["Page 2"], "Page 1").is_empty());
        assert!(find(&["Level 0"], "Level 1").is_empty());
        let exact = |text, query| find_text(&[line(text, 0)], query)[0].exact;
        assert!(exact("0K", "OK") && !exact("Invemtory", "Inventory"));
    }

    #[test]
    fn match_covers_only_the_words_found() {
        let found = find_text(&[line("File Edit View", 0)], "edit");
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].rect.x, found[0].rect.width), (50, 40));
    }
}
