//! What each piece of a job is about: many short texts in one block of memory,
//! because a job may have a million.

use std::fmt;

use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Items {
    text: String,
    /// Where each one ends. A message, and so all the text, is far under 4 GB.
    ends: Vec<u32>,
}

impl Items {
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    pub fn get(&self, index: usize) -> &str {
        let start = if index == 0 { 0 } else { self.ends[index - 1] };
        &self.text[start as usize..self.ends[index] as usize]
    }

    fn push(&mut self, item: &str) {
        self.text.push_str(item);
        self.ends.push(self.text.len() as u32);
    }
}

/// What stands in a command for the arguments that are in the item.
pub const WORDS: &str = "{words}";

/// The arguments in a text, cut where there are spaces. Quotes, of either kind, keep
/// what is inside in one.
pub fn words(text: &str) -> Result<Vec<String>, String> {
    let (mut words, mut word, mut open) = (Vec::new(), None::<String>, None);
    for letter in text.chars() {
        match (open, letter) {
            (Some(quote), _) if letter == quote => open = None,
            (None, '"' | '\'') => {
                open = Some(letter);
                word.get_or_insert_default();
            }
            (None, _) if letter.is_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(letter),
        }
    }
    if open.is_some() {
        return Err(format!("a quote is never closed: {text}"));
    }
    words.extend(word);
    Ok(words)
}

impl<T: AsRef<str>> FromIterator<T> for Items {
    fn from_iter<I: IntoIterator<Item = T>>(items: I) -> Self {
        let mut all = Self::default();
        items.into_iter().for_each(|item| all.push(item.as_ref()));
        all.text.shrink_to_fit();
        all.ends.shrink_to_fit();
        all
    }
}

impl Serialize for Items {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        to.collect_seq((0..self.len()).map(|index| self.get(index)))
    }
}

impl<'de> Deserialize<'de> for Items {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct List;
        impl<'de> Visitor<'de> for List {
            type Value = Items;

            fn expecting(&self, to: &mut fmt::Formatter) -> fmt::Result {
                to.write_str("a list of texts")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<Items, A::Error> {
                std::iter::from_fn(|| list.next_element::<String>().transpose()).collect()
            }
        }
        from.deserialize_seq(List)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn travels_as_a_plain_list() {
        let list = ["", "one", "", "dos \"ñ\"\n"];
        let items: Items = list.iter().collect();
        assert_eq!((0..items.len()).map(|index| items.get(index)).collect::<Vec<_>>(), list);
        let text = serde_json::to_string(&items).unwrap();
        assert_eq!(text, serde_json::to_string(&list).unwrap());
        assert_eq!(serde_json::from_str::<Items>(&text).unwrap(), items);
        assert!(serde_json::from_str::<Items>("[1]").is_err());
    }

    #[test]
    fn cuts_a_text_into_arguments() {
        let cut = words(r#"--rate 2e-4  --name "two words" --note='say "hi"' '' C:\new"#).unwrap();
        let expected =
            ["--rate", "2e-4", "--name", "two words", "--note=say \"hi\"", "", "C:\\new"];
        assert_eq!(cut, expected);
        assert!(words(" ").unwrap().is_empty());
        assert!(words("--name 'two").is_err());
    }
}
