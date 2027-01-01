//! What the model hears -> what was meant. Developer words, project names, and words made up from noise.
use regex::{Captures, Regex};
use std::sync::LazyLock;

type Fix = fn(&Captures) -> String;
fn at<'a>(c: &'a Captures, i: usize) -> &'a str {
    c.get(i).map_or("", |m| m.as_str())
}

static VOCABULARY: LazyLock<Vec<(Regex, Fix)>> = LazyLock::new(|| {
    let list: &[(&str, Fix)] = &[
        (r"\b(?:p|pi|pie|py)[ -]?tests?\b", |_| "pytest".into()),
        (r"\brig ?x\b", |_| "regex".into()),
        (r"\bstd ?out\b|\bstout\b", |_| "stdout".into()),
        (r"\bstd ?err\b", |_| "stderr".into()),
        (r"\bwork tree(s?)\b", |c| if at(c, 1).is_empty() { "worktree" } else { "worktrees" }.into()),
        (r"\bend[ -]point(s?)\b", |c| format!("endpoint{}", at(c, 1))),
        (r"\bsub[ -]process(es)?\b", |c| format!("subprocess{}", at(c, 1))),
        (r"\bcash ?(miss(?:es)?|hits?|lines?)\b", |c| format!("cache {}", at(c, 1))),
        (r"\blocal host\b", |_| "localhost".into()),
        (r"\bcode ?x\b|\bcodex\b|\bkodex\b", |_| "Codex".into()),
        (r"\b(ask|tell|have|let|give|hey) (?:codecs?|kodaks?)\b", |c| format!("{} Codex", at(c, 1))),
        (r"\bclaude?\b|\bclawd\b|\bcloud( code)\b", |c| format!("Claude{}", at(c, 1))),
        (r"\bgit ?hub\b", |_| "GitHub".into()),
        (r"\bj[ -]?son\b", |_| "JSON".into()),
        (r"\btype script\b", |_| "TypeScript".into()),
        (r"\bjava script\b", |_| "JavaScript".into()),
        (r"\bweb socket(s?)\b", |c| format!("WebSocket{}", at(c, 1))),
        (r"\bread me( file)|\breadme\b", |c| format!("README{}", at(c, 1))),
        (r"\bre[ -]base\b", |_| "rebase".into()),
        (r"\b(\w+)(?: dot |\.)(?:toml|tommel|coml|tomel)\b", |c| format!("{}.toml", at(c, 1))),
        (r"\b(\w+) dot (py|js|ts|json|md|rs|css|html|yaml|yml|txt)\b", |c| format!("{}.{}", at(c, 1), at(c, 2))),
    ];
    list.iter().map(|(p, f)| (Regex::new(&format!("(?i){p}")).unwrap(), *f)).collect()
});

// What speech models invent when they are given a cough, a fan or a keyboard. Never a useful order...
const FILLER: &[&str] = &[
    "uh",
    "um",
    "mm",
    "mhm",
    "mm hmm",
    "mmhmm",
    "mm mm",
    "hmm",
    "huh",
    "ah",
    "you",
    "the",
    "i",
    "a",
    "so",
    "and",
    "thanks for watching",
    "thank you for watching",
    "please subscribe",
];
// ...and these are, but only when somebody clearly said them.
const DOUBTFUL: &[&str] = &["yeah", "yes", "no", "oh", "okay", "ok", "bye", "thank you", "thanks", "all right", "right", "well", "what"];

/// `contrast` is how far the loudest moment rises above the quiet ones.
pub fn invented(text: &str, loud: f32, contrast: f32) -> bool {
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-z']+|\d+").unwrap());
    // Letters beyond a-z are words of another language, never filler.
    if text.chars().any(|c| c.is_alphabetic() && !c.is_ascii()) {
        return false;
    }
    let clear = loud > -40.0 && contrast > 12.0;
    text.to_lowercase()
        .split(['.', '!', '?', ','])
        .map(|part| WORD.find_iter(part).map(|m| m.as_str()).collect::<Vec<_>>().join(" "))
        .filter(|part| !part.is_empty())
        .all(|part| FILLER.contains(&part.as_str()) || DOUBTFUL.contains(&part.as_str()) && !clear)
}

/// Repairs developer words, then spells project names the way they are written.
pub fn tidy(text: &str, hints: &[String]) -> String {
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\w'-]+").unwrap());
    let mut text = text.to_owned();
    for (pattern, fix) in VOCABULARY.iter() {
        text = pattern.replace_all(&text, *fix).into_owned();
    }
    for hint in hints {
        let parts = parts(hint);
        let whole = parts.concat().to_lowercase();
        if parts.len() < 2 || whole.len() < 6 {
            continue; // an ordinary word needs no help
        }
        let mut words: Vec<(usize, usize, String)> = WORD
            .find_iter(&text)
            .map(|m| (m.start(), m.end(), m.as_str().chars().filter(|c| c.is_alphanumeric() || *c == '_').collect::<String>().to_lowercase()))
            .collect();
        for n in (1..=parts.len() + 1).rev() {
            for i in (0..(words.len() + 1).saturating_sub(n)).rev() {
                if i + n > words.len() {
                    continue;
                }
                let said: String = words[i..i + n].iter().map(|w| w.2.as_str()).collect();
                let close = said == whole || whole.len() >= 8 && n == parts.len() && likeness(&said, &whole) >= 0.88;
                let (from, to) = (words[i].0, words[i + n - 1].1);
                if close && !text[from..to].contains(['.', ',', ';', ':', '!', '?']) {
                    text.replace_range(from..to, hint);
                    words.drain(i..i + n);
                    for w in &mut words[i..] {
                        (w.0, w.1) = (w.0 + hint.len() + from - to, w.1 + hint.len() + from - to);
                    }
                }
            }
        }
    }
    text.trim().to_owned()
}

/// `XMLReview-2` -> XML, Review, 2
fn parts(name: &str) -> Vec<String> {
    let s: Vec<char> = name.chars().collect();
    let (mut out, mut i) = (vec![], 0);
    let run = |from: usize, f: fn(&char) -> bool| s[from..].iter().take_while(|c| f(c)).count();
    while i < s.len() {
        let upper = run(i, char::is_ascii_uppercase);
        let n = match run(i + upper, char::is_ascii_lowercase) {
            0 if upper > 0 => upper,
            0 => run(i, char::is_ascii_digit),
            _ if upper > 1 => upper - 1,
            lower => upper + lower,
        };
        if n > 0 {
            out.push(s[i..i + n].iter().collect());
        }
        i += n.max(1);
    }
    out
}

/// How alike two words are, 0 to 1: twice the letters in common runs, over all letters.
fn likeness(a: &str, b: &str) -> f64 {
    fn common(a: &[char], b: &[char]) -> usize {
        let (mut best, mut row) = ((0, 0, 0), vec![0; b.len() + 1]);
        for (i, x) in a.iter().enumerate() {
            let mut before = 0;
            for (j, y) in b.iter().enumerate() {
                let n = if x == y { before + 1 } else { 0 };
                before = std::mem::replace(&mut row[j + 1], n);
                if n > best.0 {
                    best = (n, i + 1 - n, j + 1 - n);
                }
            }
        }
        let (n, i, j) = best;
        if n == 0 { 0 } else { n + common(&a[..i], &b[..j]) + common(&a[i + n..], &b[j + n..]) }
    }
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    2.0 * common(&a, &b) as f64 / (a.len() + b.len()).max(1) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vocabulary() {
        for (said, meant) in [
            ("Run p-test and ptest.", "Run pytest and pytest."),
            ("ask code x about git hub", "ask Codex about GitHub"),
            ("make a new work tree", "make a new worktree"),
            ("cash misses are killing us", "cache misses are killing us"),
            ("edit settings dot toml", "edit settings.toml"),
            ("the test passed", "the test passed"),
            ("make a sync call", "make a sync call"),
            ("cloud storage and cloud code", "cloud storage and Claude code"),
            ("ask codecs to look", "ask Codex to look"),
            ("the video codecs", "the video codecs"),
            ("change the audio codec", "change the audio codec"),
            ("read me the read me file", "read me the README file"),
            ("open main dot rs as j son", "open main.rs as JSON"),
        ] {
            assert_eq!(tidy(said, &[]), meant);
        }
    }

    #[test]
    fn project_names() {
        let hints = ["silver-lantern", "moon-tuber", "questions", "XMLReview", "ai"].map(String::from);
        for (said, meant) in [
            ("Is Silver Lantern done, and moon tuner?", "Is silver-lantern done, and moon-tuber?"),
            ("open xml review now", "open XMLReview now"),
            ("Any question? Lantern. The moon, tuber.", "Any question? Lantern. The moon, tuber."),
            ("moon tuber, silver lantern and moontuber", "moon-tuber, silver-lantern and moon-tuber"),
            ("où est silver lantern", "où est silver-lantern"),
        ] {
            assert_eq!(tidy(said, &hints), meant);
        }
        assert_eq!(parts("XMLReview-2x"), ["XML", "Review", "2", "x"]);
        assert_eq!(parts("aiVTuber"), ["ai", "V", "Tuber"]);
    }

    #[test]
    fn made_up_words() {
        assert!(invented("Thanks for watching!", -15.0, 30.0));
        assert!(invented("Uh.", -20.0, 40.0));
        assert!(invented("Yeah. Yeah.", -45.0, 2.0));
        assert!(!invented("Yes.", -20.0, 40.0));
        assert!(!invented("Yeah, go ahead.", -45.0, 2.0));
        assert!(!invented("Да.", -20.0, 40.0));
    }
}
