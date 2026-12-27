//! Whom a Nostr account blocks: the list it publishes for its other programs, and the spam list by
//! which strangers who send what a blocked person sent are blocked too.
//!
//! The list is NIP-51's mute list (kind 10000), one event that each program replaces as a whole. Its
//! private part, where gink and 0xchat keep people, is encrypted to the account itself.

use std::collections::BTreeSet;

use nostr::nips::{nip04, nip44};
use nostr::prelude::*;

use crate::db::Db;

/// What NIP-56 lets a report say of a person.
pub const REPORTS: &[&str] = &["spam", "malware", "impersonation", "illegal", "nudity", "profanity", "other"];

/// How many letters and digits a text needs, links aside, to be told by it: many people write "hi".
const TELLING: usize = 24;

/// What a message is told by when someone else sends it again: its words, whatever their case, marks
/// and emoji, and each link that leads to more than a site's front page.
pub fn marks(text: &str) -> Vec<String> {
    let (mut marks, mut words) = (vec![], String::new());
    for word in text.split_whitespace() {
        let word = word.trim_start_matches(|c| "(<[\"'".contains(c)).trim_end_matches(|c| ")>]\"'.,!?;:".contains(c));
        let bare = word.split_once("://").map_or(word, |(_, rest)| rest);
        match bare.split('#').next().unwrap_or_default().split_once('/') {
            Some((host, path)) if host.contains('.') && !path.trim_matches('/').is_empty() => marks.push(format!("link {}/{}", host.to_lowercase(), path.trim_end_matches('/'))),
            _ => words.extend(word.to_lowercase().chars().filter(|c| c.is_alphanumeric())),
        }
    }
    if words.chars().count() >= TELLING {
        marks.push(format!("text {words}"));
    }
    marks
}

/// A published list: the tags anyone can see and the private ones.
#[derive(Default)]
pub struct List {
    open: Vec<Vec<String>>,
    private: Vec<Vec<String>>,
    /// Encrypted as NIP-04 has it, as 0xchat does, and to be left so.
    old: bool,
}

impl List {
    pub fn open(keys: &Keys, event: &Event) -> Result<Self, String> {
        let old = event.content.contains("?iv=");
        let private = match event.content.as_str() {
            "" => "[]".to_owned(),
            content if old => nip04::decrypt(keys.secret_key(), &keys.public_key(), content).map_err(|e| e.to_string())?,
            content => nip44::decrypt(keys.secret_key(), &keys.public_key(), content).map_err(|e| e.to_string())?,
        };
        Ok(Self { open: event.tags.iter().map(|tag| tag.as_slice().to_vec()).collect(), private: serde_json::from_str(&private).map_err(|e| e.to_string())?, old })
    }

    pub fn people(&self) -> BTreeSet<String> {
        self.open.iter().chain(&self.private).filter_map(|tag| Some(PublicKey::from_hex(tag.get(1).filter(|_| tag[0] == "p")?).ok()?.to_hex())).collect()
    }

    /// Adds a person, or takes them out. What else is in the list, such as words, stays as it was.
    pub fn set(&mut self, person: &str, blocked: bool) {
        let other = |tag: &Vec<String>| tag.len() < 2 || tag[0] != "p" || !tag[1].eq_ignore_ascii_case(person);
        if !blocked {
            self.open.retain(other);
            self.private.retain(other);
        } else if !self.people().contains(person) {
            self.private.push(vec!["p".into(), person.into()]);
        }
    }

    pub fn seal(&self, keys: &Keys, at: Timestamp) -> Result<Event, String> {
        let private = serde_json::to_string(&self.private).map_err(|e| e.to_string())?;
        let (secret, me) = (keys.secret_key(), keys.public_key());
        let content = if self.old { nip04::encrypt(secret, &me, private).map_err(|e| e.to_string()) } else { nip44::encrypt(secret, &me, private, nip44::Version::default()).map_err(|e| e.to_string()) }?;
        let tags = self.open.iter().map(Tag::parse).collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
        EventBuilder::new(Kind::MuteList, content).tags(tags).custom_created_at(at).finalize(keys).map_err(|e| e.to_string())
    }
}

/// Blocks a person, puts what they wrote on the spam list, and blocks the strangers already here who
/// wrote the same.
pub async fn block(db: &Db, account: i64, person: &str) -> sqlx::Result<()> {
    db.block(account, person, false).await?;
    for text in db.texts_by(account, person).await? {
        for mark in marks(&text) {
            db.add_spam(account, person, &mark).await?;
        }
    }
    for (stranger, text) in db.strangers_texts(account).await? {
        if is_spam(db, account, &stranger, &text).await? {
            db.block(account, &stranger, true).await?;
        }
    }
    Ok(())
}

/// Whether what someone not accepted wrote is on the spam list. Someone unblocked by hand is let be.
pub async fn is_spam(db: &Db, account: i64, person: &str, text: &str) -> sqlx::Result<bool> {
    for mark in marks(text) {
        if db.spam(account, person, &mark).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_told_by_its_words_and_its_links() {
        let one = marks("I usually don't message first, but I made an exception for you. Take a look: https://u.to/6TLkIg");
        assert_eq!(one, ["link u.to/6TLkIg", "text iusuallydontmessagefirstbutimadeanexceptionforyoutakealook"]);
        let again = marks("i usually don\u{2019}t message first but I made an EXCEPTION for you \u{1F60D} take a look (http://U.to/other).");
        assert_eq!(again, ["link u.to/other", one[1].as_str()]);
        assert_eq!(marks("see u.to/6TLkIg"), [one[0].as_str()]);
        for common in ["", "hi", "Hello, how are you?", "https://example.com/", "and/or", "\u{1F44B}"] {
            assert!(marks(common).is_empty(), "{common}");
        }
        assert_ne!(marks("https://youtube.com/watch?v=a"), marks("https://youtube.com/watch?v=b"));
    }

    #[test]
    fn a_list_keeps_what_else_is_in_it() {
        let (keys, [a, b, c]) = (Keys::generate(), [(); 3].map(|()| Keys::generate().public_key().to_hex()));
        for old in [true, false] {
            let private = vec![vec!["p".into(), a.clone(), String::new()], vec!["word".into(), "casino".into()]];
            let mut list = List { open: vec![vec!["p".into(), b.clone()], vec!["t".into(), "ads".into()]], private, old };
            list.set(&c, true);
            list.set(&c, true);
            list.set(&a, false);
            let event = list.seal(&keys, Timestamp::now()).unwrap();
            assert_eq!(event.content.contains("?iv="), old);
            assert!(!event.content.contains(&c));
            let read = List::open(&keys, &event).unwrap();
            assert_eq!(read.people(), [b.clone(), c.clone()].into());
            assert_eq!((read.open, read.private), (list.open, vec![vec!["word".to_owned(), "casino".into()], vec!["p".into(), c.clone()]]));
            assert!(List::open(&Keys::generate(), &event).is_err());
        }
    }
}
