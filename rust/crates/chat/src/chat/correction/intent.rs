//! Intent without action (measure only): a turn that had tools, made no tool
//! call and ended (`stop`) with a reply announcing its next step ("Let me
//! check the logs.", "Najprv vytvorím scénu…"). Nothing ran. The host only
//! reports it; whether to re-ask is decided after measurement.
//!
//! The heuristic is conservative: it reads only the last two sentences of the
//! last paragraph, needs a first-person intent phrase with an action verb
//! (English) or a first-person action verb (Slovak), and stays silent on
//! questions, offers, refusals and replies that wait for the user.
use regex::Regex;
use std::sync::LazyLock;

/// The `intent_without_action` warning's message.
pub(super) const INTENT_WITHOUT_ACTION_MESSAGE: &str = "The model ended the turn announcing a next step but called no tool, although tools were available, so nothing ran. Ask it to continue.";

const TAIL_SENTENCES: usize = 2;
const TAIL_CHARS: usize = 400;

static ENGLISH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:i'll|i will|i'm going to|i am going to|i'm gonna|i'm about to|i am about to|let me|let's)",
        r"\s+(?:(?:now|first|then|next|quickly|also|just|go ahead and|start by|begin by)\s+)*",
        r"(?:create|write|build|run|start|check|look|search|read|open|edit|update|fix|implement|add|make|",
        r"set|install|call|fetch|test|inspect|investigate|explore|analy[sz]e|generate|draft|prepare|",
        r"begin|proceed|try|use|load|save|apply|modify|change|refactor|delete|remove|deploy|execute|",
        r"launch|scan|verify|review|list|find|gather|compile|download|upload|send|query|probe|examine|",
        r"grab|pull|dig|move|rename|configure|scaffold|render|plot|compute|calculate|research|browse)\b",
    ))
    .expect("static pattern")
});

static SLOVAK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:vytvorim|napisem|spustim|skontrolujem|pozriem|precitam|otvorim|upravim|opravim|",
        r"nainstalujem|pridam|zmenim|odstranim|nasadim|overim|pripravim|zostavim|postavim|nacitam|",
        r"ulozim|vygenerujem|preskumam|analyzujem|doplnim|vyhladam|najdem|stiahnem|nahram|poslem|",
        r"zacnem|pustim sa|idem|skusim|otestujem|implementujem|nastavim|zavolam|spracujem|prejdem|",
        r"vykonam|zistim|podme)\b",
    ))
    .expect("static pattern")
});

/// A reply that waits for the user, offers, asks or refuses is not an
/// announced action the model failed to take.
const BLOCKERS: &[&str] = &[
    "let me know",
    "if you",
    "would you",
    "do you want",
    "shall i",
    "should i",
    "once you",
    "when you",
    "after you",
    "you confirm",
    "your confirmation",
    "you approve",
    "your approval",
    "can't",
    "cannot",
    "won't",
    "unable",
    "not able",
    "i'm sorry",
    "i apologize",
    "feel free",
    "ak chces",
    "ak chcete",
    "ak si zelas",
    "daj vediet",
    "dajte vediet",
    "potvrdis",
    "potvrdite",
    "potvrdenie",
    "schvalis",
    "schvalite",
    "schvalenie",
    "nemozem",
    "nedokazem",
    "nebudem",
    "neviem",
    "nesmiem",
    "bohuzial",
    "prepac",
];

/// The final reply announces a next step it did not take.
pub(super) fn announces_action(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.ends_with('?') {
        return false;
    }
    let tail = fold(&tail(trimmed));
    if tail.contains('?') || BLOCKERS.iter().any(|blocker| tail.contains(blocker)) {
        return false;
    }
    ENGLISH.is_match(&tail) || SLOVAK.is_match(&tail)
}

/// The last two sentences of the last paragraph, at most `TAIL_CHARS`.
fn tail(text: &str) -> String {
    let paragraph = text
        .rsplit("\n\n")
        .map(str::trim)
        .find(|block| !block.is_empty())
        .unwrap_or(text);
    let mut sentences = vec![];
    let mut current = String::new();
    let mut chars = paragraph.chars().peekable();
    while let Some(c) = chars.next() {
        current.push(c);
        let boundary = matches!(c, '.' | '!' | '?' | '…')
            && chars.peek().is_none_or(|next| next.is_whitespace());
        if boundary {
            sentences.push(std::mem::take(&mut current));
        }
    }
    if !current.trim().is_empty() {
        sentences.push(current);
    }
    let start = sentences.len().saturating_sub(TAIL_SENTENCES);
    let joined = sentences[start..].concat();
    let skip = joined.chars().count().saturating_sub(TAIL_CHARS);
    joined.chars().skip(skip).collect()
}

/// Lower case, typographic apostrophes as `'`, Slovak diacritics removed.
fn fold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            '\u{2019}' | '\u{2018}' | '`' => '\'',
            'á' | 'ä' => 'a',
            'č' => 'c',
            'ď' => 'd',
            'é' | 'ě' => 'e',
            'í' => 'i',
            'ĺ' | 'ľ' => 'l',
            'ň' => 'n',
            'ó' | 'ô' => 'o',
            'ŕ' | 'ř' => 'r',
            'š' => 's',
            'ť' => 't',
            'ú' | 'ů' => 'u',
            'ý' => 'y',
            'ž' => 'z',
            other => other,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::announces_action;

    #[test]
    fn announced_steps_are_detected() {
        for text in [
            "First, a tiny probe scene to confirm the renderer works, then I'll build the full level.",
            "Let me check the logs.",
            "I’ll now create the config file.",
            "Now I'm going to run the test suite and look at the failures.",
            "The plan is clear. Let's start by reading the existing module.",
            "Najprv vytvorím malú testovaciu scénu a potom postavím celý level.",
            "Teraz spustím testy.",
            "Dobre, pozriem sa na logy.",
            "Rozumiem zadaniu.\n\nPoďme na to: najprv prečítam súbor.",
        ] {
            assert!(announces_action(text), "{text}");
        }
    }

    #[test]
    fn answers_questions_offers_and_refusals_are_not() {
        for text in [
            "",
            "The capital of France is Paris.",
            "Here is the summary of the report. Let me know if you need anything else.",
            "If you'd like, I'll create a chart of these numbers.",
            "Should I run the tests now?",
            "I can't run commands in this environment.",
            "I'm sorry, but I won't delete those files.",
            "Once you confirm, I'll run the migration.",
            "I'll apply the migration after your approval.",
            "Spustím migráciu, keď to potvrdíš.",
            "I'll be happy to help with anything else.",
            "I'll run through the steps first. Step one copies the file. Step two renames it. Done: all three files are updated.",
            "I created the file and the tests pass.",
            "Hlavné mesto Slovenska je Bratislava.",
            "Ak chceš, spustím testy.",
            "Nemôžem to spustiť, nemám prístup k terminálu.",
            "Mám spustiť testy?",
            "Vytvoril som súbor a testy prešli.",
            "Let me run the tests?",
        ] {
            assert!(!announces_action(text), "{text}");
        }
    }
}
