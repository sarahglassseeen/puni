//! A command that stands beside the conversations of a group. Where each message at
//! the top of one begins a conversation of its own (a topic in Feishu, a thread in
//! Slack and Mattermost), `/stop` up there would begin one too, in which nothing runs.
//! It is about the work that runs beside it.

use std::collections::HashMap;

use punibot_core::channels::{send_with_retry, stored_target, Channel, ChannelContext, OutKind, Outbound, Target};
use punibot_core::commands::{channel_command, stop_turn, ChannelCommand};
use punibot_core::{goals, say, sessions};

/// The command in `text` when it is about a conversation that is there already.
/// (`/goal <task>` begins something, as any order does.)
pub(crate) fn about_a_topic(text: &str) -> Option<String> {
    let text = text.trim();
    let (head, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let command = head.split('@').next().unwrap_or(head).to_ascii_lowercase();
    let known = matches!(command.as_str(), "/stop" | "/new" | "/reset" | "/cancel_goal") || (command == "/goal" && rest.trim().is_empty());
    known.then_some(command)
}

/// A session of a group, as far as a command beside it has to know it.
struct Topic {
    key: String,
    /// Who wrote there last.
    who: String,
    about: String,
    runs: bool,
}

/// Which `topics` of a group (newest first) a command is about that `who` wrote
/// beside them. (By itself it would have a topic of its own, where nothing runs.)
/// Those in which PUNI works for him; else for others: he can stop that in their
/// topic as well, and has to choose when there are several; else his last one. His
/// own goal at rest comes before that of somebody else. `/new` empties no topic that
/// is at rest or not his: up here every message begins anew, and whoever answers in
/// that topic goes on with it.
fn meant<'a>(command: &str, who: &str, topics: &'a [Topic]) -> Vec<&'a Topic> {
    let of = |his: bool, runs: bool| -> Vec<&'a Topic> { topics.iter().filter(|t| t.runs == runs && (t.who == who) == his).collect() };
    let (his, others, at_rest) = (of(true, true), of(false, true), of(true, false));
    let newest = |of: Vec<&'a Topic>| -> Vec<&'a Topic> { of.into_iter().take(1).collect() };
    match command {
        "/stop" if !his.is_empty() => his,
        _ if !his.is_empty() => newest(his),
        "/new" | "/reset" => Vec::new(),
        "/stop" if !others.is_empty() => others,
        _ if !at_rest.is_empty() => newest(at_rest),
        _ => others,
    }
}

/// A command ([`about_a_topic`]) that stands beside the topics of a group.
pub(crate) struct Beside<'a> {
    pub command: String,
    /// All its words, and who wrote them (the `sender_id` in the targets of a driver).
    pub text: &'a str,
    pub who: &'a str,
    /// What the keys of the topics begin with: that of the group itself.
    pub group: String,
    /// The conversation it stands in by itself, whether there is one or not.
    pub own: String,
    /// The topic it points to, because it answers something PUNI has said about it.
    pub pointed: Option<String>,
    /// It stands below another message, not at the top: where that points to no work,
    /// nothing is emptied on a guess.
    pub below: bool,
    /// What people are called here, by their id.
    pub names: HashMap<String, String>,
    /// How to choose one of several.
    pub choose: String,
}

impl Beside<'_> {
    /// Does what it says in the topics it is about ([`meant`]). The reply goes to
    /// `target`, beside them; where they have their own answers sent stays as it was.
    /// False: this is a message like any other. So is one in a conversation that is
    /// there: it is about that one. Below PUNI's reply to a command there is none yet.
    pub async fn run(self, ctx: &ChannelContext, channel: &dyn Channel, target: Target) -> bool {
        let state = &ctx.state;
        let running = sessions::running(state).await;
        // (Its messages count: a command that was answered there leaves an empty chat.)
        let is_a_talk = |session: &str| running.contains(session) || state.db.lock().unwrap().count_messages(session).unwrap_or(0) > 0;
        if is_a_talk(&self.own) {
            return false;
        }
        let pointed = self.pointed.as_deref().filter(|session| is_a_talk(session));
        let rows = state.db.lock().unwrap().list_sessions(None).unwrap_or_default();
        // (One that was reached stays to be looked at, but there is nothing to cancel.)
        let has_goal = |key: &str| goals::read_goal(state, key).is_some_and(|g| self.command == "/goal" || g.status != "complete");
        let here = |key: &str| key.strip_prefix(&self.group).is_some_and(|rest| rest.is_empty() || rest.starts_with(':'));
        let topics: Vec<Topic> = rows
            .into_iter()
            .filter(|r| here(&r.key) && (!self.command.ends_with("goal") || has_goal(&r.key)))
            .map(|r| Topic {
                who: stored_target(state, &r.key).and_then(|t| t.meta_str("sender_id").map(str::to_string)).unwrap_or_default(),
                runs: running.contains(&r.key),
                about: r.preview,
                key: r.key,
            })
            .collect();
        let topics: Vec<&Topic> = match pointed {
            Some(session) => topics.iter().filter(|t| t.key == session).collect(),
            None if self.below && matches!(self.command.as_str(), "/new" | "/reset") => Vec::new(),
            None => meant(&self.command, self.who, &topics),
        };
        let Some(first) = topics.first() else { return false };
        let reply = if topics.len() == 1 || first.who == self.who {
            for also in &topics[1..] {
                stop_turn(state, &also.key).await;
            }
            match channel_command(state, &first.key, self.text, None).await {
                ChannelCommand::Reply(reply) => reply,
                _ => return false,
            }
        } else {
            let name = |t: &Topic| self.names.get(&t.who).map(|n| format!("{n}: ")).unwrap_or_default();
            let list: Vec<String> = topics.iter().map(|t| format!("- {}{}", name(t), sessions::short_name(&t.about, 60))).collect();
            let (n, list, choose) = (topics.len(), list.join("\n"), &self.choose);
            say!("PUNI is working on {n} things here:\n{list}\n{choose}", "PUNI đang làm {n} việc ở đây:\n{list}\n{choose}")
        };
        state.user_wrote();
        let cfg = state.config.read().await.clone();
        if let Err(e) = send_with_retry(&cfg, channel, &Outbound::text(target, reply, OutKind::Command)).await {
            eprintln!("{}: reply to {} failed: {e}", ctx.name, self.command);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_beside_the_topics() {
        for (text, command) in [("/stop", Some("/stop")), (" /STOP@bot please", Some("/stop")), ("/new", Some("/new")), ("/goal", Some("/goal")), ("/cancel_goal", Some("/cancel_goal"))] {
            assert_eq!(about_a_topic(text).as_deref(), command, "{text}");
        }
        for text in ["/goal tidy the folder", "/help", "/pairing list", "stop", "please /stop", "/stopwatch", "/", ""] {
            assert_eq!(about_a_topic(text), None, "{text}");
        }

        let topic = |key: &str, who: &str, runs: bool| Topic { key: key.into(), who: who.into(), about: String::new(), runs };
        let busy = [topic("d", "chi", false), topic("c", "an", true), topic("b", "binh", true), topic("a", "an", true)];
        let quiet = [topic("d", "binh", false), topic("c", "an", false), topic("b", "an", false)];
        let one = [topic("d", "chi", false), topic("c", "an", true)];
        for (topics, who, command, keys) in [
            // His own work first, and `/stop` means all of it.
            (&busy[..], "an", "/stop", vec!["c", "a"]),
            (&busy[..], "an", "/new", vec!["c"]),
            (&busy[..], "an", "/cancel_goal", vec!["c"]),
            (&busy[..], "binh", "/stop", vec!["b"]),
            // That of others: the only one, or he has to choose.
            (&one[..], "chi", "/stop", vec!["c"]),
            (&busy[..], "chi", "/stop", vec!["c", "b", "a"]),
            // Nobody throws away the talk of others, or his own goal for theirs.
            (&busy[..], "chi", "/new", vec![]),
            (&one[..], "chi", "/cancel_goal", vec!["d"]),
            (&one[..], "dung", "/cancel_goal", vec!["c"]),
            // Nothing runs.
            (&quiet[..], "an", "/goal", vec!["c"]),
            (&quiet[..], "an", "/stop", vec!["c"]),
            (&quiet[..], "an", "/new", vec![]),
            (&quiet[..], "chi", "/stop", vec![]),
        ] {
            let found: Vec<&str> = meant(command, who, topics).into_iter().map(|t| t.key.as_str()).collect();
            assert_eq!(found, keys, "{who} {command}");
        }
    }
}
