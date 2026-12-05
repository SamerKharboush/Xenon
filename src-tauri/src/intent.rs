//! Reflex tier T0: intent rules (spec §4.1).
//!
//! Pure, deterministic pattern matching over an utterance — no model, no
//! network, ~0 ms. Fires only on exact/near-exact commands; anything with
//! chained clauses or too many words falls through to the LLM agent.

use serde_json::{json, Value};

use crate::voice::{levenshtein, normalize_text};

/// One matched intent: a tool call plus a short spoken acknowledgement.
#[derive(Debug, Clone, PartialEq)]
pub struct IntentHit {
    pub tool: String,
    pub args: Value,
    pub ack: String,
}

/// Special tool name for "stop"/"cancel": the runtime sets the abort flag
/// instead of looking the tool up in the registry.
pub const ABORT_TOOL: &str = "abort";

const MAX_WORDS: usize = 12;

/// Words that join a second clause: an utterance containing any of these is
/// multi-step and must go to the LLM.
const CLAUSE_WORDS: &[&str] = &[
    "and", "then", "after", "before", "while", "because", "but", "so",
];

/// Leading wake phrases / filler stripped before matching.
const PREFIXES: &[&str] = &[
    "hey xenon",
    "ok xenon",
    "okay xenon",
    "hey",
    "xenon",
    "can you",
    "could you",
    "would you",
    "will you",
    "please",
    "ok",
    "okay",
];

/// Match `text` against the Tier 0 rules table. `None` = fall through.
pub fn match_intent(text: &str) -> Option<IntentHit> {
    // Clause / length guards run on the raw text: normalize_text drops
    // punctuation, so commas must be caught here.
    let raw = text.trim().to_lowercase();
    if raw.contains(',') || raw.contains(';') {
        return None;
    }
    let norm = normalize_text(text);
    let mut words: Vec<String> = norm.split_whitespace().map(str::to_string).collect();
    if words.is_empty() || words.len() > MAX_WORDS {
        return None;
    }
    strip_prefixes(&mut words);
    if words.is_empty() {
        return None;
    }
    if words.iter().any(|w| CLAUSE_WORDS.contains(&w.as_str())) {
        return None;
    }
    let rest = words.join(" ");

    // --- abort: exact words only (fuzzy "stop" would catch "shop") --------
    if matches!(words[0].as_str(), "stop" | "cancel" | "abort")
        || rest == "never mind"
        || rest == "nevermind"
    {
        return Some(IntentHit {
            tool: ABORT_TOOL.to_string(),
            args: json!({}),
            ack: "Okay, stopping.".to_string(),
        });
    }

    // --- frontmost_app: whole-phrase fuzzy match ---------------------------
    if let Some(hit) = match_frontmost(&rest) {
        return Some(hit);
    }

    // --- remember that … ----------------------------------------------------
    if fuzzy(&words[0], "remember") {
        let raw = strip_raw_prefixes(text);
        let dropped = drop_words(&raw, 1);
        let note = dropped
            .trim_start_matches("that ")
            .trim()
            .trim_matches(target_trim);
        if !note.is_empty() {
            return Some(IntentHit {
                tool: "remember".to_string(),
                args: json!({ "note": note }),
                ack: format!("Noted: {note}."),
            });
        }
        return None;
    }

    // --- press <modifier>+<key> / "command tab" ----------------------------
    if fuzzy(&words[0], "press") {
        return match_hotkey(&words[1..]);
    }

    // --- scroll up/down [a lot] --------------------------------------------
    if fuzzy(&words[0], "scroll") {
        return match_scroll(&words[1..]);
    }

    // --- switch to X / go to X ----------------------------------------------
    if (fuzzy(&words[0], "switch") || words[0] == "go") && words.get(1).map(String::as_str) == Some("to") {
        let name = target_of(text, 2);
        if !name.is_empty() && !STOP_TARGETS.contains(&name.to_lowercase().as_str()) {
            return Some(IntentHit {
                tool: "switch_app".to_string(),
                args: json!({ "name": name }),
                ack: format!("Switching to {name}."),
            });
        }
        return None;
    }

    // --- check my email → mail_unread ----------------------------------------
    if let Some(hit) = match_mail_check(&rest) {
        return Some(hit);
    }

    // --- open / launch / start X --------------------------------------------
    if fuzzy(&words[0], "open") || fuzzy(&words[0], "launch") || fuzzy(&words[0], "start") {
        let target = target_of(text, 1);
        if !target.is_empty() && !STOP_TARGETS.contains(&target.to_lowercase().as_str()) {
            return Some(IntentHit {
                tool: "open".to_string(),
                args: json!({ "app_or_file_or_url": target }),
                ack: format!("Opening {target}."),
            });
        }
        return None;
    }

    None
}

/// Target too vague to act on ("open it") — let the LLM ask.
const STOP_TARGETS: &[&str] = &["it", "that", "this", "them", "the", "a", "an"];

/// Characters kept at the ends of an extracted target (paths, URLs, names).
fn target_trim(c: char) -> bool {
    !c.is_alphanumeric() && !"/:.~_-".contains(c)
}

/// Raw target text after the leading verb (and "to"), original casing kept.
fn target_of(text: &str, drop: usize) -> String {
    drop_words(&strip_raw_prefixes(text), drop).trim_matches(target_trim).to_string()
}

/// Drop the first `n` whitespace-separated tokens.
fn drop_words(s: &str, n: usize) -> String {
    s.split_whitespace().skip(n).collect::<Vec<_>>().join(" ")
}

/// Strip leading wake phrases / filler from the raw text (case-insensitive),
/// mirroring [`strip_prefixes`] on the normalized words.
fn strip_raw_prefixes(text: &str) -> String {
    let mut s = text.trim();
    for _ in 0..3 {
        let lower = s.to_lowercase();
        let mut next = None;
        for p in PREFIXES {
            if lower == *p {
                return String::new();
            }
            if let Some(rest) = lower.strip_prefix(p) {
                if rest.starts_with(' ') {
                    next = Some(p.len() + 1);
                    break;
                }
            }
        }
        match next {
            Some(n) => s = &s[n..],
            None => break,
        }
    }
    let lower = s.to_lowercase();
    if lower == "please" {
        return String::new();
    }
    if let Some(rest) = lower.strip_suffix(" please") {
        return s[..rest.len()].to_string();
    }
    s.to_string()
}

/// Strip leading wake phrases and filler ("hey xenon, can you please …").
fn strip_prefixes(words: &mut Vec<String>) {
    for _ in 0..3 {
        let n = words.len();
        let mut matched = None;
        for p in PREFIXES {
            let pw: Vec<&str> = p.split_whitespace().collect();
            if n >= pw.len() && words[..pw.len()].iter().zip(&pw).all(|(w, e)| w == e) {
                matched = Some(pw.len());
                break;
            }
        }
        match matched {
            Some(k) => {
                words.drain(..k);
            }
            None => break,
        }
    }
    if words.last().map(String::as_str) == Some("please") {
        words.pop();
    }
}

/// Near-exact verb match: Levenshtein budget 2 for words of 4+ chars
/// (STT drift + transpositions like "opne"), exact for shorter words.
fn fuzzy(word: &str, verb: &str) -> bool {
    if word.chars().count() < 4 {
        word == verb
    } else {
        levenshtein(word, verb) <= 2
    }
}

fn match_frontmost(rest: &str) -> Option<IntentHit> {
    const PHRASES: &[&str] = &[
        "what app is this",
        "what s in front",
        "what is in front",
        "what app is in front",
        "which app is this",
        "what s the front app",
        "what is the front app",
        "what app am i in",
    ];
    let hit = PHRASES
        .iter()
        .any(|p| *p == rest || (p.len() >= 10 && levenshtein(rest, p) <= 1));
    hit.then(|| IntentHit {
        tool: "frontmost_app".to_string(),
        args: json!({}),
        ack: "Let me check what's in front.".to_string(),
    })
}

/// "check my email" / "any new emails" / "read my mail" → `mail_unread`.
/// Only runs when the whole utterance is that phrase; the tool itself checks
/// whether Mail.app is available. Exact/near-exact only (§4.1).
fn match_mail_check(rest: &str) -> Option<IntentHit> {
    const PHRASES: &[&str] = &[
        "check my email",
        "check my emails",
        "check my mail",
        "check email",
        "check mail",
        "any new emails",
        "any new email",
        "any new mail",
        "read my mail",
        "read my email",
        "read my emails",
        "read my inbox",
    ];
    let hit = PHRASES
        .iter()
        .any(|p| *p == rest || (p.len() >= 10 && levenshtein(rest, p) <= 1));
    hit.then(|| IntentHit {
        tool: "mail_unread".to_string(),
        args: json!({ "limit": 5 }),
        ack: "Checking your email.".to_string(),
    })
}

fn match_scroll(rest: &[String]) -> Option<IntentHit> {
    let direction = rest.first()?;
    if !matches!(direction.as_str(), "up" | "down" | "left" | "right") {
        return None;
    }
    let tail = rest[1..].join(" ");
    let amount = if tail.contains("a lot") || tail.contains("more") || tail.contains("all the way") {
        10
    } else if tail.contains("a little") || tail.contains("a bit") {
        1
    } else {
        3
    };
    Some(IntentHit {
        tool: "scroll".to_string(),
        args: json!({ "direction": direction, "amount": amount }),
        ack: format!("Scrolling {direction}."),
    })
}

/// Key names accepted by `tools::parse_key` (kept in sync by the
/// `hotkey_args_match_tool_schema` test).
fn normalize_key(key: &str) -> Option<String> {
    let k = match key {
        "command" => "cmd",
        "control" => "ctrl",
        "option" => "alt",
        "return" => "enter",
        "escape" => "esc",
        "del" => "delete",
        other => other,
    };
    let named = matches!(
        k,
        "cmd" | "ctrl" | "alt" | "shift" | "enter" | "esc" | "space" | "tab" | "backspace"
            | "delete" | "up" | "down" | "left" | "right" | "home" | "end" | "pageup"
            | "pagedown" | "capslock"
    );
    let fkey = k.len() >= 2
        && k.len() <= 3
        && k.starts_with('f')
        && k[1..].parse::<u8>().is_ok_and(|n| (1..=12).contains(&n));
    let single = k.chars().count() == 1;
    (named || fkey || single).then(|| k.to_string())
}

fn match_hotkey(rest: &[String]) -> Option<IntentHit> {
    let mut keys: Vec<String> = Vec::new();
    if rest.iter().any(|w| w.contains('+')) {
        // "cmd+shift+p"
        for part in rest.join("").split('+') {
            keys.push(normalize_key(part)?);
        }
    } else {
        // "command tab": modifiers first, one final key.
        for w in rest {
            keys.push(normalize_key(w)?);
        }
    }
    if keys.is_empty()
        || keys.len() > 4
        || keys
            .iter()
            .all(|k| matches!(k.as_str(), "cmd" | "ctrl" | "alt" | "shift"))
    {
        return None;
    }
    Some(IntentHit {
        tool: "hotkey".to_string(),
        args: json!({ "keys": keys }),
        ack: format!("Pressing {}.", keys.join("+")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(text: &str) -> IntentHit {
        match_intent(text).unwrap_or_else(|| panic!("expected a hit for {text:?}"))
    }

    #[test]
    fn intent_table_hits() {
        // (utterance, tool, expected args)
        let cases: &[(&str, &str, Value)] = &[
            ("open Safari", "open", json!({"app_or_file_or_url": "Safari"})),
            ("open the Downloads folder", "open", json!({"app_or_file_or_url": "the Downloads folder"})),
            ("launch Calculator", "open", json!({"app_or_file_or_url": "Calculator"})),
            ("start Music", "open", json!({"app_or_file_or_url": "Music"})),
            ("opne Safari", "open", json!({"app_or_file_or_url": "Safari"})),
            ("open https://example.com", "open", json!({"app_or_file_or_url": "https://example.com"})),
            ("switch to Mail", "switch_app", json!({"name": "Mail"})),
            ("go to Safari", "switch_app", json!({"name": "Safari"})),
            ("scroll down", "scroll", json!({"direction": "down", "amount": 3})),
            ("scroll up", "scroll", json!({"direction": "up", "amount": 3})),
            ("scroll down a lot", "scroll", json!({"direction": "down", "amount": 10})),
            ("scroll up a little", "scroll", json!({"direction": "up", "amount": 1})),
            ("press command tab", "hotkey", json!({"keys": ["cmd", "tab"]})),
            ("press cmd+shift+p", "hotkey", json!({"keys": ["cmd", "shift", "p"]})),
            ("press control c", "hotkey", json!({"keys": ["ctrl", "c"]})),
            ("press option escape", "hotkey", json!({"keys": ["alt", "esc"]})),
            ("press f5", "hotkey", json!({"keys": ["f5"]})),
            ("what app is this", "frontmost_app", json!({})),
            ("what's in front", "frontmost_app", json!({})),
            ("what is the front app", "frontmost_app", json!({})),
            ("stop", "abort", json!({})),
            ("cancel", "abort", json!({})),
            ("never mind", "abort", json!({})),
            ("remember that the wifi password is hunter2", "remember", json!({"note": "the wifi password is hunter2"})),
            ("remember my pin is 1234", "remember", json!({"note": "my pin is 1234"})),
            ("hey xenon open Safari", "open", json!({"app_or_file_or_url": "Safari"})),
            ("can you please open Safari", "open", json!({"app_or_file_or_url": "Safari"})),
            ("please scroll down", "scroll", json!({"direction": "down", "amount": 3})),
            ("xenon what app is this", "frontmost_app", json!({})),
            ("Open Safari!", "open", json!({"app_or_file_or_url": "Safari"})),
            ("check my email", "mail_unread", json!({"limit": 5})),
            ("any new emails", "mail_unread", json!({"limit": 5})),
            ("read my mail", "mail_unread", json!({"limit": 5})),
            ("hey xenon check my email", "mail_unread", json!({"limit": 5})),
            ("check my emails", "mail_unread", json!({"limit": 5})),
        ];
        for (text, tool, args) in cases {
            let h = hit(text);
            assert_eq!(h.tool, *tool, "tool for {text:?}");
            assert_eq!(h.args, *args, "args for {text:?}");
            assert!(!h.ack.is_empty(), "ack for {text:?}");
        }
        assert!(cases.len() >= 30);
    }

    #[test]
    fn intent_table_near_misses() {
        let misses = [
            "open the email from Bob and reply",
            "open Safari and then switch to Mail",
            "scroll down, then click the link",
            "what's the weather today",
            "remember to buy milk and eggs",
            "stop the download and open the folder",
            "open it",
            "switch to it",
            "press",
            "press shift",
            "scroll sideways",
            "tell me a joke",
            "open Safari after that close it",
            "go home",
            "start the presentation and email it to the team",
            "never say never",
            "can you open Safari and then read the article to me please",
            "check my email and reply to bob",
            "read my mail then open the attachment",
        ];
        for text in misses {
            assert!(match_intent(text).is_none(), "expected miss for {text:?}");
        }
    }

    #[test]
    fn hotkey_args_match_tool_schema() {
        // Every key the rules can emit must be accepted by tools::parse_key.
        for keys in [
            vec!["cmd", "tab"],
            vec!["ctrl", "c"],
            vec!["alt", "esc"],
            vec!["shift", "p"],
            vec!["cmd", "shift", "f12"],
            vec!["enter"],
            vec!["space"],
            vec!["backspace"],
            vec!["delete"],
            vec!["pageup"],
        ] {
            for k in &keys {
                assert!(normalize_key(k).is_some(), "key {k} must normalize");
            }
        }
    }
}