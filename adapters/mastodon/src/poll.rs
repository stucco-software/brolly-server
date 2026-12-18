//! Polls (Mastodon Tier 2, spec 2026-12-18, T4). Pure: the `Question` a
//! poll is written as, its validation, the tally and the `Poll` entity.
//!
//! A poll is an AS2 `Question`, `oneOf` (or `anyOf` when multiple) holding
//! one named `Note` per option. Votes are the federated shape Mastodon
//! sends: a `Create` per choice of a `Note` with the option's `name`, no
//! `content`, `inReplyTo` the question. They are counted at read, from the
//! author's inbox.

use serde_json::{Value, json};

use crate::instance::{
    POLL_MAX_CHARACTERS_PER_OPTION, POLL_MAX_EXPIRATION, POLL_MAX_OPTIONS, POLL_MIN_EXPIRATION,
};

/// The poll asked for with a status.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PollParams {
    pub options: Vec<String>,
    pub expires_in: Option<i64>,
    pub multiple: bool,
    pub hide_totals: bool,
}

/// Where the poll's own fields sit on a `Question`.
pub const HIDE_TOTALS: &str = "brolly:hideTotals";
pub const STARTED_AT: &str = "brolly:pollStartedAt";

/// Why a poll was refused: Mastodon's 422 message.
pub fn validate(poll: &PollParams, has_media: bool) -> Result<(), String> {
    if has_media {
        return Err("Validation failed: Media attachments and a poll cannot be combined".into());
    }
    if poll.options.len() < 2 {
        return Err("Validation failed: Poll must have at least 2 options".into());
    }
    if poll.options.len() > POLL_MAX_OPTIONS {
        return Err(format!(
            "Validation failed: Poll can't have more than {POLL_MAX_OPTIONS} options"
        ));
    }
    for option in &poll.options {
        let length = option.trim().chars().count();
        if length == 0 {
            return Err("Validation failed: Poll options can't be blank".into());
        }
        if option.chars().count() > POLL_MAX_CHARACTERS_PER_OPTION {
            return Err(format!(
                "Validation failed: Poll options are too long (maximum is {POLL_MAX_CHARACTERS_PER_OPTION} characters)"
            ));
        }
    }
    let mut seen = std::collections::HashSet::new();
    if !poll.options.iter().all(|o| seen.insert(o.trim())) {
        return Err("Validation failed: Poll options must be unique".into());
    }
    match poll.expires_in {
        Some(seconds) if (POLL_MIN_EXPIRATION..=POLL_MAX_EXPIRATION).contains(&seconds) => Ok(()),
        Some(_) => Err("Validation failed: Poll expiration is out of range".into()),
        None => Err("Validation failed: Poll expiration can't be blank".into()),
    }
}

/// Make `note` the poll's `Question`: its options, its end, whether totals
/// hide. `now` is when it starts, as a UNIX time; `started_at` is the
/// start a reset records (an edit that changed the options).
pub fn into_question(
    note: &mut Value,
    poll: &PollParams,
    now: time::OffsetDateTime,
    started_at: Option<&str>,
) {
    let options: Vec<Value> = poll
        .options
        .iter()
        .map(|name| json!({"type": "Note", "name": name.trim(), "replies": {"type": "Collection", "totalItems": 0}}))
        .collect();
    note["type"] = json!("Question");
    let field = if poll.multiple { "anyOf" } else { "oneOf" };
    note[field] = Value::Array(options);
    let end = now + time::Duration::seconds(poll.expires_in.unwrap_or(POLL_MIN_EXPIRATION));
    note["endTime"] = json!(rfc3339(end));
    note[HIDE_TOTALS] = json!(poll.hide_totals);
    if let Some(started) = started_at {
        note[STARTED_AT] = json!(started);
    }
}

fn rfc3339(at: time::OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Is `note` a poll?
pub fn is_question(note: &Value) -> bool {
    note["type"] == "Question" && (note["oneOf"].is_array() || note["anyOf"].is_array())
}

/// The poll's option titles, and whether it is multiple choice.
pub fn options(note: &Value) -> (Vec<String>, bool) {
    let multiple = note["anyOf"].is_array();
    let field = if multiple { "anyOf" } else { "oneOf" };
    let titles = note[field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o["name"].as_str())
        .map(str::to_string)
        .collect();
    (titles, multiple)
}

/// The params a stored `Question` was made from, to compare an edit's.
pub fn same_options(note: &Value, poll: &PollParams) -> bool {
    let (titles, multiple) = options(note);
    multiple == poll.multiple
        && titles.len() == poll.options.len()
        && titles.iter().zip(&poll.options).all(|(a, b)| a == b.trim())
}

/// When the poll's current version started: its reset time, else nothing
/// (it started with the note).
pub fn started_at(note: &Value) -> Option<&str> {
    note[STARTED_AT].as_str()
}

/// One received vote: who, which option by title, when it arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vote {
    pub voter: String,
    pub choice: String,
    pub received: String,
}

/// The counts for each option, and how many voters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tally {
    pub counts: Vec<u64>,
    pub votes: u64,
    pub voters: u64,
}

/// Count `votes` for the poll `note` (spec T4, R6): votes received after
/// the end or before a reset are ignored; on a single-choice poll only each
/// voter's earliest vote counts; on a multiple-choice poll one voter counts
/// once per option. Times compare in fixed width.
pub fn tally(note: &Value, mut votes: Vec<Vote>) -> Tally {
    let (titles, multiple) = options(note);
    let end = note["endTime"].as_str().map(crate::settings::fixed_width);
    let start = started_at(note).map(crate::settings::fixed_width);
    votes.sort_by(|a, b| {
        crate::settings::fixed_width(&a.received).cmp(&crate::settings::fixed_width(&b.received))
    });
    let mut counts = vec![0u64; titles.len()];
    let mut voters = std::collections::HashSet::new();
    let mut counted = std::collections::HashSet::new();
    for vote in votes {
        let received = crate::settings::fixed_width(&vote.received);
        if end.as_ref().is_some_and(|end| received > *end) {
            continue;
        }
        if start.as_ref().is_some_and(|start| received < *start) {
            continue;
        }
        let Some(index) = titles.iter().position(|t| *t == vote.choice) else {
            continue;
        };
        if !multiple && voters.contains(&vote.voter) {
            continue;
        }
        if !counted.insert((vote.voter.clone(), index)) {
            continue;
        }
        counts[index] += 1;
        voters.insert(vote.voter);
    }
    Tally {
        votes: counts.iter().sum(),
        counts,
        voters: voters.len() as u64,
    }
}

/// Has the poll ended at `now` (RFC 3339)?
pub fn expired(note: &Value, now: &str) -> bool {
    note["endTime"]
        .as_str()
        .is_some_and(|end| crate::settings::fixed_width(end) <= crate::settings::fixed_width(now))
}

/// The `Poll` entity (spec T4). `show_counts` is false for anyone but the
/// author while a hide-totals poll is open; `own_votes` is `None` for an
/// anonymous viewer.
pub fn entity(
    status_id: &str,
    note: &Value,
    tally: &Tally,
    now: &str,
    show_counts: bool,
    own_votes: Option<&[usize]>,
) -> Value {
    let (titles, multiple) = options(note);
    let count = |n: u64| if show_counts { json!(n) } else { Value::Null };
    let options: Vec<Value> = titles
        .iter()
        .enumerate()
        .map(|(i, title)| {
            json!({
                "title": title,
                "votes_count": count(tally.counts.get(i).copied().unwrap_or(0)),
            })
        })
        .collect();
    let mut poll = json!({
        "id": status_id,
        "expires_at": note["endTime"].clone(),
        "expired": expired(note, now),
        "multiple": multiple,
        "votes_count": count(tally.votes),
        "voters_count": count(tally.voters),
        "options": options,
        "emojis": [],
    });
    if let Some(own) = own_votes {
        poll["voted"] = json!(!own.is_empty());
        poll["own_votes"] = json!(own);
    }
    poll
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(options: &[&str]) -> PollParams {
        PollParams {
            options: options.iter().map(|s| s.to_string()).collect(),
            expires_in: Some(3600),
            multiple: false,
            hide_totals: false,
        }
    }

    fn question(multiple: bool) -> Value {
        let mut note = json!({"type": "Note", "content": "q"});
        let mut p = params(&["a", "b", "c"]);
        p.multiple = multiple;
        into_question(
            &mut note,
            &p,
            time::OffsetDateTime::from_unix_timestamp(1797552000).unwrap(),
            None,
        );
        note
    }

    fn vote(voter: &str, choice: &str, at: &str) -> Vote {
        Vote {
            voter: voter.into(),
            choice: choice.into(),
            received: at.into(),
        }
    }

    #[test]
    fn validation_follows_mastodons_rules() {
        assert!(validate(&params(&["a", "b"]), false).is_ok());
        assert!(validate(&params(&["a"]), false).is_err());
        assert!(validate(&params(&["a", "b", "c", "d", "e"]), false).is_err());
        assert!(validate(&params(&["a", "b"]), true).is_err());
        assert!(validate(&params(&["a", &"x".repeat(51)]), false).is_err());
        let mut short = params(&["a", "b"]);
        short.expires_in = Some(299);
        assert!(validate(&short, false).is_err());
        short.expires_in = Some(POLL_MAX_EXPIRATION + 1);
        assert!(validate(&short, false).is_err());
    }

    #[test]
    fn a_question_has_its_options_and_end() {
        let note = question(false);
        assert_eq!(note["type"], "Question");
        assert_eq!(note["oneOf"].as_array().unwrap().len(), 3);
        assert_eq!(note["endTime"], "2026-12-18T01:00:00Z");
        assert!(question(true)["anyOf"].is_array());
    }

    #[test]
    fn single_choice_counts_each_voters_earliest_vote() {
        let note = question(false);
        let t = tally(
            &note,
            vec![
                vote("x", "b", "2026-12-18T00:10:00Z"),
                vote("x", "a", "2026-12-18T00:05:00Z"),
                vote("y", "a", "2026-12-18T00:20:00Z"),
                vote("z", "c", "2026-12-18T02:00:00Z"),
            ],
        );
        assert_eq!(t.counts, vec![2, 0, 0]);
        assert_eq!(t.voters, 2);
        assert_eq!(t.votes, 2);
    }

    #[test]
    fn multiple_choice_counts_voters_once() {
        let note = question(true);
        let t = tally(
            &note,
            vec![
                vote("x", "a", "2026-12-18T00:10:00Z"),
                vote("x", "b", "2026-12-18T00:10:00Z"),
                vote("x", "b", "2026-12-18T00:11:00Z"),
                vote("y", "b", "2026-12-18T00:12:00Z"),
            ],
        );
        assert_eq!(t.counts, vec![1, 2, 0]);
        assert_eq!(t.voters, 2);
        assert_eq!(t.votes, 3);
    }

    #[test]
    fn hidden_counts_are_null() {
        let note = question(false);
        let poll = entity(
            "s",
            &note,
            &Tally::default(),
            "2026-12-18T00:00:00Z",
            false,
            Some(&[]),
        );
        assert_eq!(poll["votes_count"], Value::Null);
        assert_eq!(poll["options"][0]["votes_count"], Value::Null);
        assert_eq!(poll["voted"], false);
    }
}
