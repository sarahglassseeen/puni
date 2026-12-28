//! What the channel remembers of the mailbox it reads, in
//! `<data>/email/mailbox.json`: how far it has been read, and which strangers
//! got the pairing text.
//!
//! The mailbox is often the owner's normal one. What lay in it when the channel
//! was switched on is his alone, so reading begins at the UID the next mail was
//! going to get then. That mark is good for as long as the channel goes on with
//! this mailbox: mail that comes while PUNI is closed lies above it and is read
//! at the next start. Once the channel was switched off, or has read another
//! mailbox, it begins anew.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use punibot_core::pairing;
use serde::{Deserialize, Serialize};

/// The pairing text goes out in the owner's name: at most to this many
/// strangers an hour, whatever floods the mailbox.
const STRANGERS_PER_HOUR: usize = 5;
/// So many mails are kept for a second look, the latest ones.
const AGAIN_MAX: usize = 100;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Book {
    /// Whose UIDs these are; empty while no mailbox is read.
    mailbox: String,
    uidvalidity: u32,
    /// The first UID that was not looked at yet.
    uidnext: u32,
    /// Below that one, but to be looked at again.
    again: BTreeSet<u32>,
    /// Strangers who got the pairing text, and when (unix seconds).
    told: BTreeMap<String, i64>,
    /// When strangers were written to lately, also where that failed.
    #[serde(skip)]
    written: Vec<i64>,
    #[serde(skip)]
    path: PathBuf,
    #[serde(skip)]
    changed: bool,
}

pub fn path() -> PathBuf {
    punibot_core::config::data_dir().join("email").join("mailbox.json")
}

/// Whether `then` lies less than `seconds` from `now` (also when the clock was
/// set back meanwhile).
fn within(seconds: u64, now: i64, then: i64) -> bool {
    now.abs_diff(then) < seconds
}

impl Book {
    /// What is known of `mailbox`: how far it was read, unless another one was
    /// read last or the file is missing or broken. An empty name forgets that
    /// for good: no mailbox is read any more.
    pub fn load(path: PathBuf, mailbox: &str) -> Book {
        let raw = std::fs::read_to_string(&path).unwrap_or_default();
        let mut book: Book = serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap_or_default();
        if book.mailbox != mailbox {
            book = Book { mailbox: mailbox.to_string(), told: book.told, changed: true, ..Default::default() };
        }
        book.written = book.told.values().copied().collect();
        book.path = path;
        book
    }

    /// Writes down what has changed since the last time. The file is replaced
    /// in one go: half of one would make the whole mailbox look new.
    pub fn save(&mut self) {
        if !self.changed {
            return;
        }
        match self.write() {
            Ok(()) => self.changed = false,
            Err(e) => eprintln!("email: cannot save {}: {e}", self.path.display()),
        }
    }

    fn write(&self) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, &self.path)
    }

    /// The mailbox was opened: `next` is the UID the next mail will get. True
    /// when nothing is known of this mailbox, or when its UIDs were given out
    /// anew: then everything in it counts as old.
    pub fn open(&mut self, uidvalidity: u32, next: u32) -> bool {
        // (A server never takes UIDs back, unless it was set up anew itself.)
        if self.uidvalidity == uidvalidity && next >= self.uidnext {
            return false;
        }
        self.uidvalidity = uidvalidity;
        self.uidnext = next;
        self.again.clear();
        self.changed = true;
        true
    }

    /// The UID to search from.
    pub fn mark(&self) -> u32 {
        self.again.first().map_or(self.uidnext, |u| self.uidnext.min(*u))
    }

    /// Which of the `unread` mails are to be looked at, in the order of their UIDs.
    pub fn new_among(&mut self, unread: &BTreeSet<u32>) -> Vec<u32> {
        // (What the owner has read or deleted meanwhile needs no second look.)
        self.again.retain(|u| unread.contains(u));
        unread.iter().copied().filter(|u| *u >= self.uidnext || self.again.contains(u)).collect()
    }

    /// This mail is dealt with, whatever came of it, and is not looked at again.
    /// To be called in the order of the UIDs.
    pub fn settle(&mut self, uid: u32) {
        self.again.remove(&uid);
        self.read_up_to(uid.saturating_add(1));
        self.changed = true;
    }

    /// This mail was looked at, but is not dealt with: `new_among` names it again.
    pub fn look_again(&mut self, uid: u32) {
        self.settle(uid);
        self.again.insert(uid);
        if self.again.len() > AGAIN_MAX {
            self.again.pop_first();
        }
    }

    /// Everything below `next` has been looked at.
    pub fn read_up_to(&mut self, next: u32) {
        if next > self.uidnext {
            self.uidnext = next;
            self.changed = true;
        }
    }

    /// Whether a stranger may be sent the pairing text: not while the code of the
    /// last one is good.
    pub fn may_write_to(&self, address: &str, now: i64) -> bool {
        let lately = self.written.iter().filter(|t| within(3_600, now, **t)).count();
        lately < STRANGERS_PER_HOUR && !self.told.get(address).is_some_and(|t| within(pairing::lifetime("email"), now, *t))
    }

    /// A stranger was written to. `arrived`: the mail server took it; otherwise
    /// it counts for this hour, and his next mail gets another try.
    pub fn wrote_to(&mut self, address: &str, now: i64, arrived: bool) {
        self.written.retain(|t| within(3_600, now, *t));
        self.written.push(now);
        if arrived {
            self.told.retain(|_, t| within(pairing::lifetime("email"), now, *t));
            self.told.insert(address.to_string(), now);
            self.changed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400;

    fn scratch() -> PathBuf {
        std::env::temp_dir().join(format!("punibot-email-state-{}", uuid::Uuid::new_v4().simple())).join("box.json")
    }

    /// Which of the mails from 1 to `newest`, all of them unread, are to be looked at.
    fn new(b: &mut Book, newest: u32) -> Vec<u32> {
        b.new_among(&(1..=newest).collect())
    }

    #[test]
    fn old_mail_lies_below_the_mark_and_the_mark_outlives_a_restart() {
        let path = scratch();
        let mut b = Book::load(path.clone(), "a");
        assert!(b.open(7, 120), "the first look at this mailbox");
        assert_eq!(new(&mut b, 120), [120]);
        b.save();

        // Two mails came while PUNI was closed.
        let mut b = Book::load(path.clone(), "a");
        assert!(!b.open(7, 122));
        assert_eq!((b.mark(), new(&mut b, 121)), (120, vec![120, 121]));
        b.settle(120);
        b.settle(121);
        b.read_up_to(122);
        assert_eq!(new(&mut b, 122), [122]);
        b.save();
        assert_eq!(Book::load(path.clone(), "a").mark(), 122);

        // Other UIDs now, or a mailbox that was set up anew: everything is old again.
        let mut b = Book::load(path.clone(), "a");
        assert!(b.open(8, 40));
        assert_eq!(new(&mut b, 40), [40]);
        assert!(b.open(8, 5) && b.mark() == 5);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn switched_off_or_another_mailbox_begins_anew() {
        let path = scratch();
        Book::load(path.clone(), "").save();
        assert!(!path.exists(), "nothing was read yet");
        // Read up to 10, then switched off, or on with another folder for a while.
        for meanwhile in ["", "b"] {
            let mut b = Book::load(path.clone(), "a");
            b.open(7, 10);
            b.look_again(10);
            b.wrote_to("bob@x.example", 1_766_500_000, true);
            b.save();
            assert!(!Book::load(path.clone(), "a").open(7, 90), "closed only: it reads on");
            Book::load(path.clone(), meanwhile).save();

            let mut b = Book::load(path.clone(), "a");
            assert!(b.open(7, 400), "what came until then is the owner's");
            assert_eq!(new(&mut b, 400), [400]);
            assert!(!b.may_write_to("bob@x.example", 1_766_500_000 + DAY), "whom it wrote to it still knows");
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_mail_that_has_to_wait_holds_up_no_other() {
        let path = scratch();
        let mut b = Book::load(path.clone(), "a");
        b.open(7, 10);
        // 10 could not be dealt with, 11 and 12 were.
        b.look_again(10);
        b.settle(11);
        b.settle(12);
        b.read_up_to(13);
        b.save();
        let mut b = Book::load(path.clone(), "a");
        assert!(!b.open(7, 14));
        assert_eq!((b.mark(), new(&mut b, 13)), (10, vec![10, 13]));
        // Its turn comes first, and what is behind it stays new.
        b.settle(10);
        assert_eq!((b.mark(), new(&mut b, 13)), (13, vec![13]));
        // The owner has read this one himself.
        b.look_again(13);
        assert_eq!(b.new_among(&BTreeSet::from([14])), [14]);
        assert_eq!(b.mark(), 14);
        // However many there are, it does not drag all of them along.
        (14..1_000).for_each(|u| b.look_again(u));
        assert_eq!((b.mark(), b.again.len()), (1_000 - AGAIN_MAX as u32, AGAIN_MAX));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_stranger_is_written_to_once_a_week_and_only_a_few_an_hour() {
        let path = scratch();
        let now = 1_766_500_000;
        let mut b = Book::load(path.clone(), "a");
        assert!(b.may_write_to("bob@x.example", now));
        b.wrote_to("bob@x.example", now, true);
        b.save();
        // As long as his code is good, also after a restart; then he gets another.
        let mut b = Book::load(path.clone(), "a");
        assert!(!b.may_write_to("bob@x.example", now + 60) && !b.may_write_to("bob@x.example", now + 7 * DAY - 1));
        assert!(b.may_write_to("bob@x.example", now + 7 * DAY));
        for i in 0..4 {
            let who = format!("s{i}@x.example");
            assert!(b.may_write_to(&who, now + i));
            b.wrote_to(&who, now + i, true);
        }
        assert!(!b.may_write_to("late@x.example", now + 10), "five in this hour");
        b.save();
        let mut b = Book::load(path.clone(), "a");
        assert!(!b.may_write_to("late@x.example", now + 10), "also after a restart");
        assert!(b.may_write_to("late@x.example", now + 3_700));
        // What the mail server did not take is tried again with his next mail.
        b.wrote_to("late@x.example", now + 3_700, false);
        assert!(b.may_write_to("late@x.example", now + 3_701));
        // Nobody is remembered for longer than that matters.
        b.wrote_to("late@x.example", now + 8 * DAY, true);
        assert_eq!(b.told.len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_broken_file_starts_anew() {
        let path = scratch();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{not json").unwrap();
        assert!(Book::load(path.clone(), "a").open(7, 9));
        // Notepad puts a mark in front.
        std::fs::write(&path, "\u{feff}{\"mailbox\": \"a\", \"uidvalidity\": 7, \"uidnext\": 9}").unwrap();
        assert!(!Book::load(path.clone(), "a").open(7, 9));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
