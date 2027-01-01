//! What the channel remembers of the mailbox it reads, in
//! `<data>/email/mailbox.json`: how far it has been read, what is still to be done
//! with mails that were dealt with, and which strangers got the pairing text.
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
/// So many can wait for their turn: none of them is ever pushed out.
const WAITING_MAX: usize = 50;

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
    /// Those that wait for their turn: their sender is to have his answer to another
    /// mail first. They are PUNI's to answer, also when the owner has read them.
    waiting: BTreeSet<u32>,
    /// How often the download of one of these has failed.
    failures: BTreeMap<u32, u8>,
    /// Dealt with, but still to be marked as read.
    unmarked: BTreeSet<u32>,
    /// Dealt with, but still to be moved or deleted.
    leaving: BTreeSet<u32>,
    /// Those of them that were skipped: PUNI never got them to read.
    skipped: BTreeSet<u32>,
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
        // (A server that lets nobody mark anything would have it grow for ever.)
        while book.unmarked.len() > AGAIN_MAX {
            book.unmarked.pop_first();
        }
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
        self.waiting.clear();
        self.failures.clear();
        self.unmarked.clear();
        self.leaving.clear();
        self.skipped.clear();
        self.changed = true;
        true
    }

    /// The UID to search from.
    pub fn mark(&self) -> u32 {
        self.again.first().map_or(self.uidnext, |u| self.uidnext.min(*u))
    }

    /// Which mails are to be looked at, in the order of their UIDs: of the `unread`
    /// ones, and those that wait for their turn.
    pub fn new_among(&mut self, unread: &BTreeSet<u32>) -> Vec<u32> {
        // (What the owner has read or deleted meanwhile needs no second look.)
        self.again.retain(|u| unread.contains(u));
        self.failures.retain(|u, _| self.again.contains(u) || self.waiting.contains(u));
        let new: BTreeSet<u32> = unread.iter().copied().filter(|u| *u >= self.uidnext || self.again.contains(u)).chain(self.waiting.iter().copied()).collect();
        new.into_iter().collect()
    }

    /// This mail is dealt with, whatever came of it, and is not looked at again.
    /// To be called in the order of the UIDs.
    pub fn settle(&mut self, uid: u32) {
        self.again.remove(&uid);
        self.waiting.remove(&uid);
        self.failures.remove(&uid);
        // (What an earlier look has noted for it counts no more.)
        self.left(uid);
        self.read_up_to(uid.saturating_add(1));
        self.changed = true;
    }

    /// This mail was looked at, but is not dealt with: `new_among` names it again.
    pub fn look_again(&mut self, uid: u32) {
        if self.waiting.contains(&uid) {
            return self.wait(uid);
        }
        self.settle(uid);
        self.again.insert(uid);
        if self.again.len() > AGAIN_MAX {
            self.again.pop_first();
        }
    }

    /// This mail waits for its turn: `new_among` names it until it is dealt with.
    pub fn wait(&mut self, uid: u32) {
        self.settle(uid);
        self.waiting.insert(uid);
    }

    /// Whether this mail can wait for its turn, as it may do already.
    pub fn has_room(&self, uid: u32) -> bool {
        self.waiting.contains(&uid) || self.waiting.len() < WAITING_MAX
    }

    /// The mails that wait, as a mailbox is asked for them; "" for none.
    pub fn waiting(&self) -> String {
        self.waiting.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
    }

    /// Of the mails that wait only these still lie in the mailbox.
    pub fn still_there(&mut self, uids: &BTreeSet<u32>) {
        let before = self.waiting.len();
        self.waiting.retain(|u| uids.contains(u));
        self.changed |= self.waiting.len() < before;
    }

    /// The download of this mail has failed: it is to be looked at again, but
    /// not in the same way for ever, so each time counts, also over a restart.
    pub fn failed(&mut self, uid: u32) {
        let times = self.failures(uid).saturating_add(1);
        self.look_again(uid);
        self.failures.insert(uid, times);
    }

    pub fn failures(&self, uid: u32) -> u8 {
        self.failures.get(&uid).copied().unwrap_or(0)
    }

    /// What is still to be done with a mail that is dealt with: to mark it as read,
    /// to move or delete it. It is written down with `settle`, for the poll can end
    /// at any moment, and nobody looks at that mail again.
    pub fn owe(&mut self, uid: u32, mark: bool, leave: bool) {
        if mark {
            self.unmarked.insert(uid);
        }
        if leave {
            self.leaving.insert(uid);
        }
        self.changed |= mark || leave;
    }

    /// The same for a mail that was skipped. The settings may be others by the time
    /// it can go, and they say for themselves what becomes of those.
    pub fn owe_skipped(&mut self, uid: u32, mark: bool, leave: bool) {
        self.owe(uid, mark, leave);
        if leave {
            self.skipped.insert(uid);
        }
    }

    pub fn was_skipped(&self, uid: u32) -> bool {
        self.skipped.contains(&uid)
    }

    pub fn unmarked(&self) -> Vec<u32> {
        self.unmarked.iter().copied().collect()
    }

    pub fn marked(&mut self, uid: u32) {
        self.changed |= self.unmarked.remove(&uid);
    }

    /// Which mails can go: never one that is not marked yet.
    pub fn leaving(&self) -> Vec<u32> {
        self.leaving.difference(&self.unmarked).copied().collect()
    }

    pub fn left(&mut self, uid: u32) {
        self.changed |= self.leaving.remove(&uid);
        self.skipped.remove(&uid);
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

    /// Mails that wait for the answer to another one: none is pushed out.
    #[test]
    fn very_many_mails_do_not_all_wait() {
        let mut b = Book::load(scratch(), "a");
        b.open(7, 1);
        let handed_on: Vec<u32> = (1..=300).filter(|uid| !b.has_room(*uid) || { b.wait(*uid); false }).collect();
        b.read_up_to(301);
        assert_eq!((handed_on[0], handed_on.len() + new(&mut b, 300).len()), (51, 300));
        // Nor by those that have to be looked at again for another reason.
        (301..500).for_each(|uid| b.look_again(uid));
        assert_eq!((new(&mut b, 500).len(), b.mark()), (50 + AGAIN_MAX + 1, 400));
        assert!(b.has_room(1) && !b.has_room(500), "whoever waits goes on waiting");
    }

    /// The owner opens such a mail in his own program: PUNI answers it all the same.
    /// It is forgotten once it is gone.
    #[test]
    fn a_mail_waits_for_its_turn_until_it_is_gone() {
        let path = scratch();
        let mut b = Book::load(path.clone(), "a");
        b.open(7, 10);
        b.settle(10);
        b.wait(11);
        b.wait(12);
        b.look_again(13);
        b.save();
        let mut b = Book::load(path.clone(), "a");
        assert_eq!((b.waiting().as_str(), b.mark()), ("11,12", 13));
        // 11 and 13 were read meanwhile, 14 has come.
        assert_eq!(b.new_among(&BTreeSet::from([12, 14])), [11, 12, 14]);
        // Its download fails: it goes on waiting, and that is counted.
        b.failed(11);
        assert_eq!((b.new_among(&BTreeSet::new()), b.failures(11)), (vec![11, 12], 1));
        b.settle(11);
        assert_eq!((b.new_among(&BTreeSet::new()), b.failures(11)), (vec![12], 0));
        b.save();
        // The owner has deleted it.
        let mut b = Book::load(path.clone(), "a");
        b.still_there(&BTreeSet::from([12]));
        assert_eq!((b.waiting().as_str(), b.changed), ("12", false));
        b.still_there(&BTreeSet::new());
        assert!(b.new_among(&BTreeSet::new()).is_empty() && b.waiting().is_empty() && b.changed);
        // A mailbox that was set up anew has other mails.
        b.wait(20);
        assert!(b.open(8, 30) && b.waiting().is_empty());
        // (What PUNI wrote before it knew of this.)
        std::fs::write(&path, "{\"mailbox\": \"a\", \"uidvalidity\": 7, \"uidnext\": 9, \"again\": [5]}").unwrap();
        let mut b = Book::load(path.clone(), "a");
        assert!(!b.open(7, 9) && b.waiting().is_empty() && b.new_among(&BTreeSet::from([5])) == [5]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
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
    fn failed_downloads_are_counted_over_a_restart() {
        let path = scratch();
        let mut b = Book::load(path.clone(), "a");
        b.open(7, 10);
        b.failed(10);
        b.save();
        let mut b = Book::load(path.clone(), "a");
        assert_eq!((new(&mut b, 11), b.failures(10), b.failures(11)), (vec![10, 11], 1, 0));
        // The one behind it goes first, and does not take it along.
        b.settle(11);
        b.failed(10);
        assert_eq!((new(&mut b, 11), b.failures(10)), (vec![10], 2));
        // Dealt with, or read by the owner himself: nothing is left of it.
        b.settle(10);
        assert_eq!((new(&mut b, 11), b.failures(10)), (vec![], 0));
        b.failed(12);
        assert!(b.new_among(&BTreeSet::new()).is_empty() && b.failures.is_empty());
        b.failed(13);
        assert!(b.open(8, 20) && b.failures.is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn what_is_owed_to_a_mail_outlives_a_restart() {
        let path = scratch();
        let mut b = Book::load(path.clone(), "a");
        b.open(7, 10);
        for (uid, leave) in [(10, true), (11, false), (12, true)] {
            b.settle(uid);
            b.owe(uid, uid != 12, leave);
        }
        b.save();
        let mut b = Book::load(path.clone(), "a");
        assert_eq!((b.unmarked(), b.leaving()), (vec![10, 11], vec![12]), "10 has to be marked first");
        b.marked(10);
        b.left(12);
        b.save();
        let mut b = Book::load(path.clone(), "a");
        assert_eq!((b.unmarked(), b.leaving()), (vec![11], vec![10]));
        // Which of them nobody has read is known as well, until one is read after all.
        b.look_again(13);
        b.owe_skipped(13, false, true);
        b.owe_skipped(14, false, false);
        b.save();
        let mut b = Book::load(path.clone(), "a");
        assert_eq!((b.leaving(), [10, 13, 14].map(|uid| b.was_skipped(uid))), (vec![10, 13], [false, true, false]));
        b.settle(13);
        assert_eq!((b.leaving(), b.was_skipped(13)), (vec![10], false));
        b.owe(13, false, true);
        assert_eq!((b.leaving(), b.was_skipped(13)), (vec![10, 13], false));
        // Under other UIDs these would be other mails.
        assert!(b.open(8, 40) && b.unmarked().is_empty() && b.leaving().is_empty());
        // A server that lets nothing be marked does not get more and more to do.
        (40..400).for_each(|uid| b.owe(uid, true, false));
        b.save();
        assert_eq!(Book::load(path.clone(), "a").unmarked(), (300..400).collect::<Vec<u32>>());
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
