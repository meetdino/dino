//! A search for what was said, through the agents' own folders: the conversations dino lists are
//! the ones looked in, and one it was said in is listed with those named for it.

include!("../../../scripts/test_home.rs");

mod lab;

use dino_core::{history, said};
use lab::Lab;

fn claude(entrypoint: &str, cwd: &str, turns: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (role, text) in turns {
        let content = if *role == "user" { serde_json::json!(text) } else { serde_json::json!([{"type": "text", "text": text}]) };
        out += &serde_json::json!({"type": role, "cwd": cwd, "entrypoint": entrypoint, "message": {"role": role, "content": content}}).to_string();
        out.push('\n');
    }
    out
}

#[test]
fn a_search_lists_the_conversations_it_was_said_in() {
    let lab = Lab::new("said");
    unsafe { std::env::remove_var("CLAUDE_CONFIG_DIR") };
    let project = lab.home.join(".claude/projects/-work-app");
    // Said in it, and nothing of it in its title or folder.
    lab.write(&project.join("aaaa.jsonl"), &claude("cli", "/work/app", &[("user", "Fix the login page"), ("assistant", "The Pelican migration broke it.")]));
    // Named for it, never said.
    lab.write(&project.join("bbbb.jsonl"), &claude("cli", "/work/pelican", &[("user", "Tidy the readme"), ("assistant", "Done.")]));
    lab.write(&project.join("cccc.jsonl"), &claude("cli", "/work/app", &[("user", "Add a test"), ("assistant", "Added.")]));
    // A headless run isn't listed, so it isn't looked in; nor is a subagent's own file.
    lab.write(&project.join("dddd.jsonl"), &claude("sdk-cli", "/work/app", &[("user", "Count the pelican sightings"), ("assistant", "Seven pelican sightings.")]));
    lab.write(&project.join("aaaa/subagents/agent-1.jsonl"), &claude("cli", "/work/app", &[("user", "Look for the pelican"), ("assistant", "Found the pelican.")]));
    // Codex's, by the message its screen showed.
    let codex = lab.uuid(1);
    let meta = serde_json::json!({"type": "session_meta", "payload": {"id": codex, "cwd": "/work/app", "source": "cli"}});
    let message = |text: &str| serde_json::json!({"type": "event_msg", "payload": {"type": "user_message", "message": text}});
    let rollout = lab.codex_rollout(&codex);
    lab.write(&rollout, &format!("{meta}\n{}\n{}\n", message("List the files"), message("Where does the pelican config live?")));

    // A conversation Codex went on with in a new file: the one written last is looked in, the
    // one a page of it is read from.
    let earlier = lab.home.join(format!(".codex/sessions/2026/10/01/rollout-2026-10-01T10-00-00-{codex}.jsonl"));
    lab.write(&earlier, &format!("{meta}\n{}\n", message("Where does the osprey nest?")));
    std::fs::File::options().write(true).open(&earlier).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600)).unwrap();
    assert_eq!(dino_core::transcript::codex_path(&codex), Some(rollout));
    assert!(said::said("osprey").unwrap().is_empty());

    let hits = said::said("PELICAN").unwrap();
    let mut ids: Vec<&str> = hits.keys().map(String::as_str).collect();
    ids.sort();
    let mut expected = vec!["aaaa", codex.as_str()];
    expected.sort();
    assert_eq!(ids, expected);
    assert_eq!((hits["aaaa"].role.as_str(), hits["aaaa"].text.as_str()), ("assistant", "The Pelican migration broke it."));
    assert_eq!(hits[&codex].role, "user");

    // Listed: where it was said, and what's named for it. Each word, wherever it is.
    let listed = |query: &str, hits: &std::collections::HashMap<String, said::Said>| {
        let mut ids: Vec<String> = history::finished(&[], None, query, hits).0.into_iter().map(|f| f.session_id).collect();
        ids.sort();
        ids
    };
    let mut expected = vec!["aaaa".to_string(), "bbbb".to_string(), codex.clone()];
    expected.sort();
    assert_eq!(listed("pelican", &hits), expected);
    assert_eq!(listed("pelican", &Default::default()), ["bbbb"]);
    assert_eq!(listed("readme pelican", &Default::default()), ["bbbb"]);
    assert!(listed("pelican heron", &Default::default()).is_empty());
}
