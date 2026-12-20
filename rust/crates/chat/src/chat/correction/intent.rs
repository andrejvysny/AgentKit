//! Intent without action (measure only): a turn that had tools, made no tool
//! call and ended (`stop`) with a reply announcing its next step ("Let me
//! check the logs.", "Najprv vytvorím scénu…"). Nothing ran. The host only
//! reports it; whether to re-ask is decided after measurement.
//!
//! The heuristic is conservative. The announcement must be the final sentence
//! of the last paragraph: a first-person future cue (English `I'll`, `let me`,
//! `I'm going to`; a Slovak first-person perfective verb) toward an operation
//! on the environment (create, write, build, run, search, read, open, fetch,
//! call, …). Generic verbs (`list`, `make`, `try`, `prepare`, …) never count;
//! `check`, `look at`, `find`, `use` and the like count only with a file,
//! tool or similar object. A sentence that carries its own result after a
//! colon ("Let me list them: a, b, c.") is not an announcement. Questions,
//! offers, refusals and replies that wait for the user stay silent.
use regex::Regex;
use std::sync::LazyLock;

/// The `intent_without_action` warning's message.
pub(super) const INTENT_WITHOUT_ACTION_MESSAGE: &str = "The model ended the turn announcing a next step but called no tool, although tools were available, so nothing ran. Ask it to continue.";

/// Sentences read for blockers; the announcement itself is the last one.
const CONTEXT_SENTENCES: usize = 2;
const TAIL_CHARS: usize = 400;

const EN_INTENT: &str = r"\b(?:i'll|i will|i'm going to|i am going to|i'm gonna|i'm about to|i am about to|let me|let's)\s+(?:(?:now|first|then|next|quickly|also|just|go ahead and)\s+)*";

/// Operations on the environment, as a verb and as a gerund after
/// `start by` / `begin by`.
const EN_ACTION: &str = concat!(
    r"(?:create|write|build|run|search|read|open|edit|update|fix|implement|add|install|",
    r"call|fetch|test|inspect|load|save|apply|modify|change|refactor|delete|remove|deploy|",
    r"execute|launch|scan|download|upload|query|probe|examine|rename|move|copy|configure|",
    r"scaffold|render|plot|compile|generate|grep|clone|commit|patch|invoke|restart|browse)",
);
const EN_ACTION_ING: &str = concat!(
    r"(?:creating|writing|building|running|searching|reading|opening|editing|updating|",
    r"fixing|implementing|adding|installing|calling|fetching|testing|inspecting|loading|",
    r"saving|applying|modifying|changing|refactoring|deleting|removing|deploying|executing|",
    r"launching|scanning|downloading|uploading|querying|probing|examining|renaming|moving|",
    r"copying|configuring|scaffolding|rendering|compiling|generating|cloning|browsing)",
);
/// Verbs that name an operation only with an environment object.
const EN_OBJECT_VERB: &str = concat!(
    r"(?:check|checking|look|looking|find|finding|use|using|review|reviewing|verify|",
    r"verifying|explore|exploring|investigate|investigating|analy[sz]e|analy[sz]ing|",
    r"dig|digging|grab|grabbing|pull|pulling)",
);
const EN_OBJECT: &str = concat!(
    r"\b(?:files?|folders?|director(?:y|ies)|repo(?:sitory)?|codebase|code|modules?|",
    r"source|config(?:uration)?|logs?|tests?|output|errors?|tools?|scripts?|database|",
    r"schema|tables?|terminal|commands?|servers?|packages?|dependencies|functions?|",
    r"class(?:es)?|docs|documentation|pages?|websites?|site|urls?|web|api|endpoints?|",
    r"containers?|branch(?:es)?|commits?|diff|workspace|project|environment)\b",
);

static ENGLISH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"{EN_INTENT}(?:{EN_ACTION}\b|(?:start|begin)\s+(?:by\s+)?{EN_ACTION_ING}\b|(?:(?:start|begin)\s+(?:by\s+)?)?{EN_OBJECT_VERB}\b[^:;]{{0,60}}?{EN_OBJECT})"
    ))
    .expect("static pattern")
});

/// Slovak first-person perfective verbs (future meaning) of an operation.
const SK_ACTION: &str = concat!(
    r"\b(?:vytvorim|napisem|spustim|precitam|otvorim|upravim|opravim|nainstalujem|pridam|",
    r"zmenim|odstranim|nasadim|nacitam|ulozim|vygenerujem|vyhladam|stiahnem|nahram|",
    r"otestujem|implementujem|nastavim|zavolam|vykonam|postavim|zostavim|spracujem)\b",
);
/// Slovak verbs that name an operation only with an environment object.
const SK_OBJECT_VERB: &str =
    r"\b(?:skontrolujem|pozriem|overim|preskumam|analyzujem|najdem|doplnim)\b";
const SK_OBJECT: &str = concat!(
    r"\b(?:subor|log|kod|priecin|adresar|repozitar|konfigur|test|vystup|chyb|nastroj|",
    r"skript|databaz|tabulk|server|prikaz|terminal|modul|strank|web|projekt)\w*",
);

static SLOVAK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"{SK_ACTION}|{SK_OBJECT_VERB}[^:;]{{0,60}}?{SK_OBJECT}"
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
    let sentences = tail_sentences(trimmed);
    let context = fold(&sentences.concat());
    if context.contains('?') || BLOCKERS.iter().any(|blocker| context.contains(blocker)) {
        return false;
    }
    let last = fold(sentences.last().map_or("", String::as_str));
    [&*ENGLISH, &*SLOVAK]
        .iter()
        .flat_map(|pattern| pattern.find_iter(&last))
        .any(|announced| !answers_itself(&last[announced.end()..]))
}

/// The sentence goes on to give its own result after a colon.
fn answers_itself(rest: &str) -> bool {
    rest.split_once(':')
        .is_some_and(|(_, after)| after.chars().any(char::is_alphanumeric))
}

/// The last `CONTEXT_SENTENCES` sentences of the last paragraph, each cut to
/// at most `TAIL_CHARS` from its end.
fn tail_sentences(text: &str) -> Vec<String> {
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
    let start = sentences.len().saturating_sub(CONTEXT_SENTENCES);
    sentences
        .drain(start..)
        .map(|sentence| {
            let skip = sentence.chars().count().saturating_sub(TAIL_CHARS);
            sentence.chars().skip(skip).collect()
        })
        .collect()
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
            "I found the cause. I'll use the shell tool to restart the server.",
            "Skontrolujem logy servera.",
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
            "Let me list the three options: fast, cheap, and safe.",
            "I'll make sure the migration is backward compatible.",
            "I'll run the tests. All 42 passed and the build is green.",
            "Let me check: the value is 42.",
            "Let me read the logs: the error is a timeout at 12:03.",
            "I'll try to keep it short.",
            "Let me find a better word for it.",
            "Skúsim to vysvetliť jednoduchšie.",
            "Idem na to.",
        ] {
            assert!(!announces_action(text), "{text}");
        }
    }
}
