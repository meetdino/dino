//! What was said in conversations: the search behind the session browser. Each conversation kept
//! as a file is read through for the words asked for, its newest part first. Nothing is kept
//! between searches, so nothing can fall behind the files.

use std::collections::HashMap;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};

use crate::agent::Agent;

/// Where a search's words were said in a conversation: its newest turn with all of them.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Said {
    /// Who said it: a `history::Turn`'s role.
    pub role: String,
    /// The words around the first of them, on one line.
    pub text: String,
    /// Where that turn's line ends in the conversation's file: a `Conversation` request's
    /// `before` for the page that ends with it.
    pub at: u64,
}

/// This much of a file is read at a time, from its end.
const CHUNK: u64 = 4 << 20;

/// The search asked for last. One asked for before it stops: the app asks again as the user
/// types, and no longer wants the earlier answer.
static NEWEST: AtomicU64 = AtomicU64::new(0);

/// The conversations where every word of `query` was said in one turn (in any case), by
/// conversation id, with where. The turns are the ones dino shows of a conversation
/// (`Agent::line_turns`): what was typed, what the agent wrote and its tool calls in brief, not
/// what tools gave back.
/// `None` when a newer search was asked for meanwhile.
pub fn said(query: &str) -> Option<HashMap<String, Said>> {
    let me = NEWEST.fetch_add(1, Ordering::SeqCst) + 1;
    let files = crate::agent::all().into_iter().flat_map(|a| a.transcripts().into_iter().map(move |(id, p)| (a, id, p))).collect();
    among(files, query, &|| NEWEST.load(Ordering::SeqCst) != me)
}

/// `said` among `files` (each an agent's conversation, by id), until `stale`.
fn among(files: Vec<(&dyn Agent, String, PathBuf)>, query: &str, stale: &(dyn Fn() -> bool + Sync)) -> Option<HashMap<String, Said>> {
    let Some(find) = Find::new(query) else { return Some(HashMap::new()) };
    let next = AtomicUsize::new(0);
    let out = Mutex::new(HashMap::new());
    // Half the Mac's cores at most: its agents' calls go through this process too.
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get() / 2).clamp(1, 8);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                while let Some((a, id, path)) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if stale() {
                        return;
                    }
                    if let Some(hit) = find.in_file(*a, path, stale) {
                        out.lock().unwrap().insert(id.clone(), hit);
                    }
                }
            });
        }
    });
    (!stale()).then(|| out.into_inner().unwrap())
}

struct Find {
    /// The query's words, in lowercase.
    words: Vec<String>,
    /// Looked for in a file's bytes, in any ASCII case, before any of it is read as turns: the
    /// longest run of a word that is in the file as typed. (Text is there as JSON: a quote or a
    /// backslash isn't. A letter outside ASCII is, but in one case only, so a query with no ASCII
    /// in it finds text in lowercase or with no case, not a Cyrillic or Greek capital.)
    needle: Vec<u8>,
    /// Where in the needle its rarest byte is: the one looked for first.
    rare: usize,
}

impl Find {
    /// `None` for no words.
    fn new(query: &str) -> Option<Find> {
        let words: Vec<String> = query.to_lowercase().split_whitespace().map(String::from).collect();
        let run = |keep: fn(u8) -> bool| words.iter().flat_map(|w| w.as_bytes().split(move |b| !keep(*b))).filter(|r| !r.is_empty()).max_by_key(|r| r.len()).map(<[u8]>::to_vec);
        let needle = run(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
            .or_else(|| run(|b| b != b'"' && b != b'\\'))
            // Only quotes and backslashes: each is in the file, after a backslash.
            .or_else(|| words.first().map(|w| w.as_bytes()[..1].to_vec()))?;
        let rare = (0..needle.len()).min_by_key(|&i| common(needle[i])).unwrap_or(0);
        Some(Find { words, needle, rare })
    }

    /// The newest turn of `a`'s conversation in `path` with the words.
    fn in_file(&self, a: &dyn Agent, path: &Path, stale: &dyn Fn() -> bool) -> Option<Said> {
        let f = std::fs::File::open(path).ok()?;
        let mut end = f.metadata().ok()?.len();
        // The end of a line that begins before what's been read so far.
        let mut rest: Vec<u8> = vec![];
        while end > 0 && !stale() {
            let start = end.saturating_sub(CHUNK);
            let mut buf = vec![0; (end - start) as usize];
            f.read_exact_at(&mut buf, start).ok()?;
            buf.append(&mut rest);
            // Whole lines only: one begun before `start` waits for its beginning.
            let from = if start == 0 { 0 } else { memchr::memchr(b'\n', &buf).map_or(buf.len(), |i| i + 1) };
            if let Some(hit) = self.in_lines(a, path, &buf[from..], start + from as u64) {
                return Some(hit);
            }
            buf.truncate(from);
            rest = buf;
            end = start;
        }
        None
    }

    /// The newest turn with the words in `lines` (whole lines, which begin at `base` in `path`).
    fn in_lines(&self, a: &dyn Agent, path: &Path, lines: &[u8], base: u64) -> Option<Said> {
        let mut end = lines.len();
        while let Some(at) = rfind(&lines[..end], &self.needle, self.rare) {
            let from = memchr::memrchr(b'\n', &lines[..at]).map_or(0, |i| i + 1);
            let to = memchr::memchr(b'\n', &lines[at..]).map_or(lines.len(), |i| at + i);
            if let Ok(line) = std::str::from_utf8(&lines[from..to]) {
                let turns = a.line_turns(line, path, base + from as u64);
                let said = turns.iter().rev().filter(|t| t.role != "note").map(|t| (t, t.text.to_lowercase())).find(|(_, lower)| self.words.iter().all(|w| lower.contains(w.as_str())));
                if let Some((t, lower)) = said {
                    return Some(Said { role: t.role.clone(), text: around(&t.text, &lower, &self.words[0]), at: base + to as u64 + 1 });
                }
            }
            end = from;
        }
        None
    }
}

/// How common byte `b` is in a conversation's file, roughly.
fn common(b: u8) -> u8 {
    match b {
        b'j' | b'k' | b'q' | b'v' | b'w' | b'x' | b'z' => 1,
        b'e' | b't' | b'a' | b'o' | b'i' | b'n' | b's' | b'r' | b',' | b':' | b'{' | b'}' | b'[' | b']' | b'.' | b'/' | b'-' | b'_' => 3,
        b'a'..=b'z' | b'0'..=b'9' => 2,
        _ => 1,
    }
}

/// The last place `needle` (in lowercase) is in `hay`, in any ASCII case; its byte `rare` is
/// looked for first.
fn rfind(hay: &[u8], needle: &[u8], rare: usize) -> Option<usize> {
    let (lower, upper) = (needle[rare], needle[rare].to_ascii_uppercase());
    // The rare byte of a needle that fits is no later than this.
    let mut end = (hay.len() + rare + 1).checked_sub(needle.len())?;
    while let Some(at) = memchr::memrchr2(lower, upper, &hay[..end]) {
        let start = at.checked_sub(rare)?;
        if hay[start..start + needle.len()].eq_ignore_ascii_case(needle) {
            return Some(start);
        }
        end = at;
    }
    None
}

/// `text` around where `word` first is in it (`lower`: it in lowercase), on one line.
fn around(text: &str, lower: &str, word: &str) -> String {
    // Lowercase is as long, character for character, but for a few letters: with those, it's shown.
    let text = if text.chars().count() == lower.chars().count() { text } else { lower };
    let at = lower.find(word).map_or(0, |i| lower[..i].chars().count());
    let from = at.saturating_sub(40);
    let mut shown = text.chars().skip(from);
    let mut out = shown.by_ref().take(200).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    if from > 0 {
        out.insert(0, '…');
    }
    if shown.next().is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(name: &str, kept: &[(&str, &str, String)]) -> (PathBuf, Vec<(&'static dyn Agent, String, PathBuf)>) {
        let dir = std::env::temp_dir().join(format!("dino-said-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let files = kept
            .iter()
            .map(|(agent, id, text)| {
                let p = dir.join(format!("{id}.jsonl"));
                std::fs::write(&p, text).unwrap();
                (crate::agent::agent(agent).unwrap(), id.to_string(), p)
            })
            .collect();
        (dir, files)
    }

    fn user(text: &str) -> String {
        serde_json::json!({"type": "user", "message": {"role": "user", "content": text}}).to_string() + "\n"
    }

    fn assistant(text: &str) -> String {
        serde_json::json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}}).to_string() + "\n"
    }

    fn tool_result(text: &str) -> String {
        serde_json::json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "content": text}]}}).to_string() + "\n"
    }

    #[test]
    fn a_conversation_is_found_by_what_was_said_in_it() {
        let one = user("Why does the Notarization step fail?") + &tool_result("the walrus log") + &assistant("Apple answered 403: the agreement isn't accepted.");
        let two = user("Rename the walrus module") + &assistant("Done: it's \"seal\" now.");
        let rollout = serde_json::json!({"type": "event_msg", "payload": {"type": "user_message", "message": "ship the walrus release"}}).to_string() + "\n";
        let (dir, files) = files("found", &[("claude", "one", one.clone()), ("claude", "two", two), ("codex", "three", rollout)]);
        let search = |q: &str| among(files.clone(), q, &|| false).unwrap();

        // In any case; the words around it, and where its line ends.
        let hits = search("notarization");
        assert_eq!(hits.keys().collect::<Vec<_>>(), ["one"]);
        let first_line = one.find('\n').unwrap() as u64 + 1;
        assert_eq!(hits["one"], Said { role: "user".into(), text: "Why does the Notarization step fail?".into(), at: first_line });
        // Every word, in one turn, in any order; not one word here and one there.
        assert_eq!(search("403 apple").keys().collect::<Vec<_>>(), ["one"]);
        assert!(search("notarization 403").is_empty());
        // What a tool gave back isn't something said: conversation one has "walrus" only there.
        let mut walrus: Vec<_> = search("WALRUS").into_keys().collect();
        walrus.sort();
        assert_eq!(walrus, ["three", "two"]);
        // Text is in the file as JSON: a quote typed is still found.
        assert_eq!(search("\"seal\"")["two"].role, "assistant");
        assert!(search("  ").is_empty());
        // A newer search: this one has no answer.
        assert_eq!(among(files.clone(), "walrus", &|| true), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_newest_turn_with_the_words_is_the_one_told_however_long_the_file() {
        // Longer than is read at a time, with lines across where the reads meet, one of them
        // longer than a read.
        let filler = assistant(&"lorem ipsum dolor ".repeat(4000));
        let long = tool_result(&"x".repeat(CHUNK as usize + 1000));
        let mut text = user("the heron is early");
        let early = text.len() as u64;
        while (text.len() as u64) < 2 * CHUNK + CHUNK / 2 {
            text += &filler;
        }
        text += &long;
        text += &user("Blåbær: the Heron is late");
        let late = text.len() as u64;
        text += &assistant(&format!("{}the osprey landed{}", "lorem ".repeat(100), " ipsum".repeat(100)));
        text += &filler;
        let (dir, files) = files("long", &[("claude", "long", text)]);
        let search = |q: &str| among(files.clone(), q, &|| false).unwrap();

        assert_eq!(search("heron")["long"], Said { role: "user".into(), text: "Blåbær: the Heron is late".into(), at: late });
        assert_eq!(search("heron early")["long"].at, early);
        // A letter outside ASCII, by the rest of its word.
        assert_eq!(search("BLÅBÆR")["long"].at, late);
        // Shown around the word, not from the start of a long turn.
        let shown = &search("osprey")["long"].text;
        assert!(shown.starts_with("…lorem ") && shown.contains("the osprey landed ipsum") && shown.ends_with('…') && shown.chars().count() <= 202, "{shown}");
        assert!(search("dolor")["long"].text.starts_with("lorem ipsum dolor"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Codex writes a message twice, and a page shows one of the two, by the lines around it:
    /// wherever the words are found, the page up to there shows the turn.
    #[test]
    fn a_page_up_to_where_it_was_said_shows_it() {
        let event = |kind: &str, text: &str| serde_json::json!({"type": "event_msg", "payload": {"type": kind, "message": text}}).to_string() + "\n";
        let item =
            |role: &str, text: &str| serde_json::json!({"type": "response_item", "payload": {"type": "message", "role": role, "content": [{"type": "output_text", "text": text}]}}).to_string() + "\n";
        let codex = crate::agent::agent("codex").unwrap();
        // The event after the item, the item after the event, and a rollout with no events.
        let after =
            event("user_message", "go") + &item("assistant", "The kestrel flew.") + &event("agent_message", "The kestrel flew.") + &item("assistant", "Done.") + &event("agent_message", "Done.");
        let before =
            event("user_message", "go") + &event("agent_message", "The kestrel flew.") + &item("assistant", "The kestrel flew.") + &event("agent_message", "Done.") + &item("assistant", "Done.");
        let none = item("user", "go") + &item("assistant", "The kestrel flew.") + &item("assistant", "Done.");
        let (dir, files) = files("page", &[("codex", "after", after), ("codex", "before", before), ("codex", "none", none)]);
        let hits = among(files.clone(), "kestrel", &|| false).unwrap();
        assert_eq!(hits.len(), 3);
        for (_, id, path) in &files {
            let page = crate::history::page(codex, path, Some(hits[id].at)).unwrap();
            assert_eq!(page.turns.last(), Some(&crate::history::turn("assistant", "The kestrel flew.")), "{id}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_last_place_in_any_case() {
        assert_eq!(rfind(b"GitHub and github", b"github", 0), Some(11));
        assert_eq!(rfind(b"GitHub and gitlab", b"github", 5), Some(0));
        assert_eq!(rfind(b"hub", b"github", 2), None);
        assert_eq!(rfind(b"ithub", b"github", 5), None);
        assert_eq!(rfind(b"", b"a", 0), None);
    }
}
