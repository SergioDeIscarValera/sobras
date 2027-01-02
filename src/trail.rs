//! What a machine has read already of a conversation. Each request has all that was said
//! before, and a model that keeps it in memory only reads what is new.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The most steps of a trail, from its end: who reads less than that is not worth it.
const STEPS: usize = 32;
/// The most that is known of a machine.
const KNOWN: usize = 4096;
/// Bytes of a step in a text that has no messages.
const STEP: usize = 1024;
/// What an image or a sound counts as, in bytes of text: it is long, but soon read.
const SEEN: u32 = 4096;

/// The start of a request up to several points of it: a hash, and its bytes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Trail(Vec<(u64, u32)>);

impl Trail {
    /// Of a request of the OpenAI API: a step for each message, or for each part of a text.
    pub fn of(body: &Value) -> Self {
        let mut hasher = blake3::Hasher::new();
        // They are written before the messages.
        hasher.update(body["tools"].to_string().as_bytes());
        let mut bytes = 0;
        let mut step = |part: &[u8], size: u32| {
            hasher.update(part);
            bytes += size;
            let hash = hasher.finalize();
            let first = hash.as_bytes().first_chunk().expect("it has 32 bytes");
            (u64::from_le_bytes(*first), bytes)
        };
        let mut steps: Vec<_> = match (&body["messages"], &body["prompt"]) {
            (Value::Array(messages), _) => {
                let size = |message: &Value, text: &str| match &message["content"] {
                    Value::Array(parts) => parts.iter().map(size).sum(),
                    _ => text.len() as u32,
                };
                let texts = messages.iter().map(|message| (message, message.to_string()));
                texts.map(|(message, text)| step(text.as_bytes(), size(message, &text))).collect()
            }
            (_, Value::String(text)) => {
                text.as_bytes().chunks(STEP).map(|part| step(part, part.len() as u32)).collect()
            }
            _ => Vec::new(),
        };
        steps.drain(..steps.len().saturating_sub(STEPS));
        Self(steps)
    }
}

/// How much there is to read in a part of a message.
fn size(part: &Value) -> u32 {
    if part["type"] == "text" { part.to_string().len() as u32 } else { SEEN }
}

/// What one machine has read lately.
#[derive(Default)]
pub struct Known {
    steps: HashMap<u64, u64>,
    turn: u64,
}

impl Known {
    pub fn note(&mut self, trail: &Trail) {
        self.turn += 1;
        self.steps.extend(trail.0.iter().map(|(hash, _)| (*hash, self.turn)));
        if self.steps.len() > KNOWN {
            let mut turns: Vec<_> = self.steps.values().copied().collect();
            turns.sort_unstable();
            let old = turns[KNOWN / 2];
            self.steps.retain(|_, turn| *turn > old);
        }
    }
}

/// The bytes of a request that a machine would have to read.
pub fn unread(trail: &Trail, known: Option<&Known>) -> u32 {
    let all = trail.0.last().map_or(0, |(_, bytes)| *bytes);
    let read = |known: &Known| {
        trail.0.iter().rev().find(|(hash, _)| known.steps.contains_key(hash)).map(|step| step.1)
    };
    all - known.and_then(read).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn talk(said: &[&str]) -> Trail {
        let messages = said.iter().map(|text| json!({ "role": "user", "content": text }));
        Trail::of(&json!({ "messages": messages.collect::<Vec<_>>() }))
    }

    #[test]
    fn only_what_is_new_of_a_conversation_is_read() {
        let mut known = Known::default();
        let (first, second) = (talk(&["a", "b"]), talk(&["a", "b", "answer", "c"]));
        assert_eq!(unread(&first, Some(&known)), unread(&first, None));
        known.note(&first);
        assert_eq!(unread(&first, Some(&known)), 0);
        let new = unread(&second, Some(&known));
        assert!(new > 0 && new == unread(&second, None) - unread(&first, None));
        // Another one that only begins the same way, and one that does not.
        assert!(
            unread(&talk(&["a", "other"]), Some(&known)) < unread(&talk(&["a", "other"]), None)
        );
        assert_eq!(unread(&talk(&["b", "a"]), Some(&known)), unread(&talk(&["b", "a"]), None));
    }

    #[test]
    fn a_long_text_goes_by_parts_and_other_tools_are_another_start() {
        let mut known = Known::default();
        let text = |size| Trail::of(&json!({ "prompt": "a".repeat(size) }));
        known.note(&text(STEP * 3));
        assert_eq!(unread(&text(STEP * 4), Some(&known)), STEP as u32);
        let with = |tools| Trail::of(&json!({ "tools": tools, "messages": ["a"] }));
        known.note(&with(json!(["one"])));
        assert_eq!(unread(&with(json!(["one"])), Some(&known)), 0);
        assert!(unread(&with(json!(["two"])), Some(&known)) > 0);
    }

    #[test]
    fn an_image_is_not_read_as_if_it_was_a_text() {
        let ask = |image: &str| {
            let image = json!({ "type": "image_url", "image_url": { "url": image } });
            let text = json!({ "type": "text", "text": "what is this?" });
            Trail::of(&json!({ "messages": [{ "role": "user", "content": [text, image] }] }))
        };
        let (one, other) = ("a".repeat(1 << 20), "b".repeat(1 << 20));
        let mut known = Known::default();
        known.note(&ask(&one));
        assert!((SEEN..2 * SEEN).contains(&unread(&ask(&one), None)));
        assert_eq!(unread(&ask(&one), Some(&known)), 0);
        assert_eq!(unread(&ask(&other), Some(&known)), unread(&ask(&other), None));
    }

    #[test]
    fn what_is_known_does_not_grow_for_ever() {
        let mut known = Known::default();
        for number in 0..KNOWN * 3 {
            known.note(&talk(&[&number.to_string()]));
        }
        assert!(known.steps.len() <= KNOWN);
        assert_eq!(unread(&talk(&[&(KNOWN * 3 - 1).to_string()]), Some(&known)), 0);
        assert!(unread(&talk(&["0"]), Some(&known)) > 0);
    }
}
