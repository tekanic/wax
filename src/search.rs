//! Search filters. The search box takes Gmail's own syntax (`from:ana
//! has:attachment after:2026/01/01 -is:read`), so the same text goes to
//! Gmail unchanged and the cache answers it too while Gmail is asked. An
//! operator the cache can't answer (`label:`, `OR`, `larger:` …) makes the
//! search Gmail-only rather than showing wrong local matches.

use chrono::{Local, NaiveDate, TimeZone};

#[derive(Clone, Debug, PartialEq)]
pub enum Field {
    /// Subject, people, preview and body.
    Any,
    From,
    /// To and Cc.
    To,
    Subject,
    Filename,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Cond {
    Text(Field, String),
    HasAttachment,
    Unread,
    Starred,
    Important,
    /// Unix seconds: sent on or after.
    After(i64),
    /// Unix seconds: sent before.
    Before(i64),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Clause {
    pub negated: bool,
    pub cond: Cond,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    pub clauses: Vec<Clause>,
    /// Uses something only Gmail can answer.
    pub gmail_only: bool,
}

/// The search box's words, keeping "quoted phrases" and `op:"quoted"`
/// values together.
pub fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for ch in text.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                cur.push(ch);
            }
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn unquote(s: &str) -> String {
    s.trim_matches('"').to_string()
}

/// `2026/01/31`, `2026-01-31` or `01/31/2026` as local midnight, or Unix
/// seconds as Gmail also takes them.
fn date(s: &str) -> Option<i64> {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse().ok();
    }
    let s = s.replace('-', "/");
    let d = NaiveDate::parse_from_str(&s, "%Y/%m/%d")
        .or_else(|_| NaiveDate::parse_from_str(&s, "%m/%d/%Y"))
        .ok()?;
    Local.from_local_datetime(&d.and_hms_opt(0, 0, 0)?).earliest().map(|t| t.timestamp())
}

/// `7d`, `2m`, `1y` in seconds (a month is 30 days, as Gmail counts).
fn age(s: &str) -> Option<i64> {
    let unit = s.chars().last()?;
    let n: i64 = s[..s.len() - unit.len_utf8()].parse().ok().filter(|n| *n >= 0)?;
    let day = 86_400;
    n.checked_mul(match unit.to_ascii_lowercase() {
        'd' => day,
        'm' => 30 * day,
        'y' => 365 * day,
        _ => return None,
    })
}

/// Operators that take a value. One still waiting for its value (`from:`
/// just added by a chip) is left out until something is typed after it.
const VALUED: &[&str] = &[
    "from", "to", "cc", "bcc", "subject", "filename", "has", "is", "after", "before", "newer_than", "older_than",
    "label", "in", "category", "larger", "smaller", "list", "deliveredto", "rfc822msgid",
];

fn unfinished(word: &str) -> bool {
    word.trim_start_matches('-').strip_suffix(':').is_some_and(|op| VALUED.contains(&op.to_ascii_lowercase().as_str()))
}

pub fn parse(text: &str, now: i64) -> Query {
    let mut q = Query::default();
    for token in tokens(text).into_iter().filter(|t| !unfinished(t)) {
        let (negated, word) = match token.strip_prefix('-') {
            Some(rest) if !rest.is_empty() => (true, rest),
            _ => (false, token.as_str()),
        };
        if matches!(word, "OR" | "AND" | "|") || word.starts_with(['(', '{']) || word.ends_with([')', '}']) {
            q.gmail_only = true;
            continue;
        }
        let cond = match word.split_once(':') {
            Some((op, value)) if !value.is_empty() && !op.contains('"') => {
                let v = unquote(value);
                match (op.to_ascii_lowercase().as_str(), v.to_ascii_lowercase().as_str()) {
                    ("from", _) => Some(Cond::Text(Field::From, v)),
                    ("to" | "cc", _) => Some(Cond::Text(Field::To, v)),
                    ("subject", _) => Some(Cond::Text(Field::Subject, v)),
                    ("filename", _) => Some(Cond::Text(Field::Filename, v)),
                    ("has", "attachment") => Some(Cond::HasAttachment),
                    ("is", "unread") => Some(Cond::Unread),
                    ("is", "read") => {
                        // is:read is "not unread".
                        q.clauses.push(Clause { negated: !negated, cond: Cond::Unread });
                        continue;
                    }
                    ("is", "starred") => Some(Cond::Starred),
                    ("is", "important") => Some(Cond::Important),
                    ("after", _) => date(&v).map(Cond::After),
                    ("before", _) => date(&v).map(Cond::Before),
                    ("newer_than", _) => age(&v).map(|a| Cond::After(now - a)),
                    ("older_than", _) => age(&v).map(|a| Cond::Before(now - a)),
                    // A word with a colon in it (a time, a URL) is just text.
                    (op, v) if v.starts_with("//") || !op.chars().all(|c| c.is_ascii_alphabetic() || c == '_') => {
                        Some(Cond::Text(Field::Any, unquote(word)))
                    }
                    _ => None,
                }
            }
            _ => Some(Cond::Text(Field::Any, unquote(word))),
        };
        match cond {
            Some(Cond::Text(_, ref t)) if t.is_empty() => {}
            Some(cond) => q.clauses.push(Clause { negated, cond }),
            None => q.gmail_only = true,
        }
    }
    q
}

/// The query as Gmail takes it. A date becomes Unix seconds at local
/// midnight: Gmail reads a bare date in Pacific time, and the cache in
/// yours, so near midnight the two would disagree about a message.
pub fn for_gmail(text: &str) -> String {
    tokens(text)
        .into_iter()
        .filter(|t| !unfinished(t))
        .map(|t| match t.split_once(':') {
            Some((op, value)) if matches!(op.trim_start_matches('-').to_ascii_lowercase().as_str(), "after" | "before") => {
                match date(value) {
                    Some(ts) => format!("{op}:{ts}"),
                    None => t, // not a date: Gmail can say so
                }
            }
            _ => t,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ----- Filter chips ----------------------------------------------------------

/// The quick filters under the search box: each adds or removes one word.
pub const CHIPS: &[(&str, &str)] = &[
    ("Unread", "is:unread"),
    ("Starred", "is:starred"),
    ("Attachments", "has:attachment"),
    ("Last 7 days", "newer_than:7d"),
    ("Last 30 days", "newer_than:30d"),
];

/// Starters that leave the cursor after the colon for a name or address.
pub const PREFIXES: &[(&str, &str)] = &[("From", "from:"), ("To", "to:"), ("Subject", "subject:")];

pub fn has_word(text: &str, word: &str) -> bool {
    tokens(text).iter().any(|t| t.eq_ignore_ascii_case(word))
}

/// The search text with `word` added at the end, or taken out if it's
/// there. Picking one date range replaces another.
pub fn toggle_word(text: &str, word: &str) -> String {
    let mut words = tokens(text);
    if words.iter().any(|t| t.eq_ignore_ascii_case(word)) {
        words.retain(|t| !t.eq_ignore_ascii_case(word));
    } else {
        // Its opposite (-is:unread or is:read for is:unread) would leave
        // nothing to match.
        let negated = format!("-{word}");
        let flipped = match word {
            "is:unread" => "is:read",
            "is:read" => "is:unread",
            _ => "",
        };
        words.retain(|t| !t.eq_ignore_ascii_case(&negated) && !t.eq_ignore_ascii_case(flipped));
        if word.starts_with("newer_than:") {
            words.retain(|t| !t.to_ascii_lowercase().starts_with("newer_than:"));
        }
        words.push(word.to_string());
    }
    words.join(" ")
}

/// The search text with `prefix` (e.g. `from:`) added at the end, ready
/// for a name. An empty one already at the end is left alone.
pub fn add_prefix(text: &str, prefix: &str) -> String {
    let words = tokens(text);
    if words.last().is_some_and(|w| w.eq_ignore_ascii_case(prefix)) {
        return words.join(" ");
    }
    let mut out = words.join(" ");
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(prefix);
    out
}

/// A line under the search box saying what it understands.
pub const HELP: &str = "from:  to:  subject:  has:attachment  filename:pdf  is:unread  is:starred  \
                        after:2026/01/31  before:  newer_than:7d  \"exact phrase\"  -word to leave out";

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn text(f: Field, s: &str) -> Clause {
        Clause { negated: false, cond: Cond::Text(f, s.into()) }
    }

    #[test]
    fn plain_words_search_everything() {
        let q = parse("budget  review", NOW);
        assert_eq!(q.clauses, vec![text(Field::Any, "budget"), text(Field::Any, "review")]);
        assert!(!q.gmail_only);
    }

    #[test]
    fn operators_and_phrases() {
        let q = parse("from:ana to:\"Bo Li\" subject:invoice has:attachment \"next steps\" -is:starred", NOW);
        assert_eq!(
            q.clauses,
            vec![
                text(Field::From, "ana"),
                text(Field::To, "Bo Li"),
                text(Field::Subject, "invoice"),
                Clause { negated: false, cond: Cond::HasAttachment },
                text(Field::Any, "next steps"),
                Clause { negated: true, cond: Cond::Starred },
            ]
        );
        assert!(!q.gmail_only);
    }

    #[test]
    fn read_is_not_unread() {
        assert_eq!(parse("is:read", NOW).clauses, vec![Clause { negated: true, cond: Cond::Unread }]);
        assert_eq!(parse("-is:read", NOW).clauses, vec![Clause { negated: false, cond: Cond::Unread }]);
    }

    #[test]
    fn dates_and_ages() {
        let q = parse("after:2026/01/31 before:2026-02-28 newer_than:7d older_than:1y", NOW);
        let jan31 = date("2026/01/31").unwrap();
        assert_eq!(q.clauses[0].cond, Cond::After(jan31));
        assert_eq!(q.clauses[1].cond, Cond::Before(date("2026/02/28").unwrap()));
        assert_eq!(q.clauses[2].cond, Cond::After(NOW - 7 * 86_400));
        assert_eq!(q.clauses[3].cond, Cond::Before(NOW - 365 * 86_400));
        assert_eq!(date("01/31/2026"), Some(jan31));
        assert!(parse("after:soon", NOW).gmail_only);
        for typo in ["newer_than:7é", "older_than:é", "newer_than:d", "newer_than:99999999999999999y"] {
            assert!(parse(typo, NOW).gmail_only, "{typo}");
        }
    }

    #[test]
    fn what_only_gmail_can_answer() {
        for q in ["label:work", "in:sent", "larger:5M", "a OR b", "{a b}", "(a b)", "list:dev", "has:drive"] {
            assert!(parse(q, NOW).gmail_only, "{q}");
        }
        // Colons in ordinary words aren't operators.
        assert_eq!(parse("10:30", NOW).clauses, vec![text(Field::Any, "10:30")]);
        assert!(!parse("https://example.com", NOW).gmail_only);
    }

    #[test]
    fn gmail_gets_the_same_instants_as_the_cache() {
        let (jan31, feb28) = (date("2026/01/31").unwrap(), date("2026-02-28").unwrap());
        assert_eq!(
            for_gmail("from:ana after:2026-01-31 -before:02/28/2026"),
            format!("from:ana after:{jan31} -before:{feb28}")
        );
        assert_eq!(parse(&for_gmail("after:2026/01/31"), NOW).clauses[0].cond, Cond::After(jan31), "seconds read back the same");
        assert_eq!(for_gmail("after:soon"), "after:soon");
        assert_eq!(for_gmail("a-b \"x  y\""), "a-b \"x  y\"");
    }

    #[test]
    fn chips_add_and_remove_words() {
        assert_eq!(toggle_word("", "is:unread"), "is:unread");
        assert_eq!(toggle_word("ana is:unread", "is:unread"), "ana");
        assert_eq!(toggle_word("ana newer_than:7d", "newer_than:30d"), "ana newer_than:30d");
        assert!(has_word("x IS:UNREAD", "is:unread"));
        assert_eq!(add_prefix("ana", "from:"), "ana from:");
        assert_eq!(add_prefix("ana from:", "from:"), "ana from:");
        assert_eq!(add_prefix("", "to:"), "to:");
        assert_eq!(toggle_word("a -is:unread", "is:unread"), "a is:unread");
        assert_eq!(toggle_word("a is:read", "is:unread"), "a is:unread");
    }

    #[test]
    fn an_operator_without_its_value_waits() {
        assert_eq!(parse("ana from:", NOW).clauses, vec![text(Field::Any, "ana")]);
        assert!(parse("from:", NOW).clauses.is_empty());
        assert!(!parse("-to:", NOW).gmail_only);
        assert_eq!(for_gmail("ana from:"), "ana");
        assert_eq!(for_gmail("from:"), "");
    }
}
