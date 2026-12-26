#![allow(clippy::unwrap_used)]
use std::collections::BTreeMap;

use scone_core::embed::HashEmbedder;
use scone_core::llm::ExtractedFact;
use scone_core::{Engine, RecallOpts, SconeError, auth};
use serde_json::Value;

const SAID: &str = "2024-03-02T12:00:00.000Z";
const LATER: &str = "2024-05-02T12:00:00.000Z";

fn open(dir: &std::path::Path) -> (Engine, auth::ScopedSpace) {
    let mut engine = Engine::open(dir, Box::new(HashEmbedder::new(64))).unwrap();
    let space = auth::resolve(&mut engine, "default", true).unwrap();
    (engine, space)
}

fn fact(object: &str, confidence: f32) -> ExtractedFact {
    ExtractedFact {
        subject: "mark".into(),
        predicate: "drinks".into(),
        object: object.into(),
        confidence,
    }
}

fn say(engine: &mut Engine, space: &auth::ScopedSpace, text: &str, when: &str) -> i64 {
    engine
        .import_episode(space, "note", text, None, Some(when))
        .unwrap()
        .0
}

fn states(engine: &Engine, space: &auth::ScopedSpace) -> Vec<(String, String)> {
    let mut held: Vec<(String, String)> = engine
        .export_jsonl(space)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|record| record["type"] == "fact")
        .map(|record| {
            (
                record["object"].as_str().unwrap().to_owned(),
                record["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    held.sort();
    held
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(object, status)| (object.to_string(), status.to_string()))
        .collect()
}

fn id_of(engine: &Engine, space: &auth::ScopedSpace, object: &str) -> i64 {
    engine
        .facts_list(space, true)
        .unwrap()
        .into_iter()
        .chain(engine.facts_pending(space).unwrap())
        .find(|held| held.object == object)
        .unwrap()
        .fact_id
}

#[test]
fn a_backup_with_undecided_and_declined_facts_restores() {
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut a, space) = open(from.path());
    let episode = say(&mut a, &space, "mark drinks tea, cola and mate", SAID);
    a.set_propose_below(Some(0.6)).unwrap();
    a.apply_facts(&space, episode, &[fact("cola", 0.3), fact("mate", 0.3)])
        .unwrap();
    a.facts_decline(&space, id_of(&a, &space, "cola"), "a joke")
        .unwrap();
    a.apply_facts(&space, episode, &[fact("tea", 0.9)]).unwrap();
    let held = pairs(&[
        ("cola", "declined"),
        ("mate", "proposed"),
        ("tea", "active"),
    ]);
    assert_eq!(states(&a, &space), held);

    let (mut b, there) = open(to.path());
    let report = b
        .import_jsonl(&there, &a.export_jsonl(&space).unwrap())
        .unwrap();
    assert_eq!((report.episodes, report.facts), (1, 3));
    assert_eq!(states(&b, &there), held);
    let recalled = b
        .recall(&there, "mark drinks", &RecallOpts::default())
        .unwrap();
    let shown: Vec<&str> = recalled.facts.iter().map(|f| f.object.as_str()).collect();
    assert_eq!(shown, ["tea"]);
}

#[test]
fn an_older_backup_does_not_reopen_what_ended_since() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, space) = open(dir.path());
    let first = say(&mut engine, &space, "mark drinks tea", SAID);
    engine
        .apply_facts(&space, first, &[fact("tea", 0.9)])
        .unwrap();
    let backup = engine.export_jsonl(&space).unwrap();
    let second = say(&mut engine, &space, "mark drinks coffee now", LATER);
    engine
        .apply_facts(&space, second, &[fact("coffee", 0.9)])
        .unwrap();
    let held = pairs(&[("coffee", "active"), ("tea", "closed")]);
    assert_eq!(states(&engine, &space), held);

    let report = engine.import_jsonl(&space, &backup).unwrap();
    assert_eq!((report.facts, report.facts_updated), (0, 0));
    assert_eq!(states(&engine, &space), held);

    engine
        .facts_close(&space, id_of(&engine, &space, "coffee"), "gave it up")
        .unwrap();
    engine.import_jsonl(&space, &backup).unwrap();
    assert!(engine.facts_list(&space, false).unwrap().is_empty());
}

#[test]
fn a_later_backup_ends_what_is_still_open_here() {
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut a, space) = open(from.path());
    let episode = say(&mut a, &space, "mark drinks tea", SAID);
    a.apply_facts(&space, episode, &[fact("tea", 0.9)]).unwrap();
    let (mut b, there) = open(to.path());
    b.import_jsonl(&there, &a.export_jsonl(&space).unwrap())
        .unwrap();
    a.facts_close(&space, id_of(&a, &space, "tea"), "gave it up")
        .unwrap();

    let later = a.export_jsonl(&space).unwrap();
    let report = b.import_jsonl(&there, &later).unwrap();
    assert_eq!((report.facts, report.facts_updated), (0, 1));
    assert_eq!(states(&b, &there), pairs(&[("tea", "closed")]));
    assert_eq!(
        b.export_jsonl(&there).unwrap(),
        later,
        "the end and its reason"
    );
    let again = b.import_jsonl(&there, &later).unwrap();
    assert_eq!((again.facts, again.facts_updated), (0, 0));
}

#[test]
fn a_decision_about_a_proposal_is_carried_and_never_undone() {
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut a, space) = open(from.path());
    let episode = say(&mut a, &space, "mark drinks cola", SAID);
    a.set_propose_below(Some(0.6)).unwrap();
    a.apply_facts(&space, episode, &[fact("cola", 0.3)])
        .unwrap();
    let undecided = a.export_jsonl(&space).unwrap();
    let (mut b, there) = open(to.path());
    b.import_jsonl(&there, &undecided).unwrap();

    a.facts_approve(&space, id_of(&a, &space, "cola")).unwrap();
    let approved = a.export_jsonl(&space).unwrap();
    a.import_jsonl(&space, &undecided).unwrap();
    assert_eq!(states(&a, &space), pairs(&[("cola", "active")]));

    b.facts_decline(&there, id_of(&b, &there, "cola"), "a joke")
        .unwrap();
    b.import_jsonl(&there, &approved).unwrap();
    assert_eq!(states(&b, &there), pairs(&[("cola", "declined")]));

    let third = tempfile::tempdir().unwrap();
    let (mut c, elsewhere) = open(third.path());
    c.import_jsonl(&elsewhere, &undecided).unwrap();
    let report = c.import_jsonl(&elsewhere, &approved).unwrap();
    assert_eq!((report.facts, report.facts_updated), (0, 1));
    assert_eq!(states(&c, &elsewhere), pairs(&[("cola", "active")]));
}

#[test]
fn a_fact_that_ended_and_was_said_again_at_one_moment_keeps_both() {
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut a, space) = open(from.path());
    let first = say(&mut a, &space, "mark drinks tea", SAID);
    a.apply_facts(&space, first, &[fact("tea", 0.9)]).unwrap();
    a.facts_close(&space, id_of(&a, &space, "tea"), "a slip")
        .unwrap();
    let second = say(&mut a, &space, "yes, mark does drink tea", SAID);
    a.apply_facts(&space, second, &[fact("tea", 0.9)]).unwrap();
    let held = pairs(&[("tea", "active"), ("tea", "closed")]);
    assert_eq!(states(&a, &space), held);

    let backup = a.export_jsonl(&space).unwrap();
    let (mut b, there) = open(to.path());
    assert_eq!(b.import_jsonl(&there, &backup).unwrap().facts, 2);
    assert_eq!(states(&b, &there), held);
    let again = b.import_jsonl(&there, &backup).unwrap();
    assert_eq!((again.facts, again.facts_updated), (0, 0));
    assert_eq!(states(&b, &there), held);
}

#[test]
fn a_fact_from_another_store_takes_its_place_by_date() {
    let (old, new) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut a, space) = open(old.path());
    let episode = say(&mut a, &space, "mark drinks tea", SAID);
    a.apply_facts(&space, episode, &[fact("tea", 0.9)]).unwrap();
    let (mut b, there) = open(new.path());
    let episode = say(&mut b, &there, "mark drinks coffee now", LATER);
    b.apply_facts(&there, episode, &[fact("coffee", 0.9)])
        .unwrap();
    let (older, newer) = (
        a.export_jsonl(&space).unwrap(),
        b.export_jsonl(&there).unwrap(),
    );

    let held = pairs(&[("coffee", "active"), ("tea", "closed")]);
    let report = a.import_jsonl(&space, &newer).unwrap();
    assert_eq!((report.facts, report.facts_updated), (1, 1));
    assert_eq!(states(&a, &space), held);
    let report = b.import_jsonl(&there, &older).unwrap();
    assert_eq!((report.facts, report.facts_updated), (1, 0));
    assert_eq!(states(&b, &there), held);
    for engine in [(&a, &space), (&b, &there)] {
        let tea = engine
            .0
            .facts_list(engine.1, true)
            .unwrap()
            .into_iter()
            .find(|held| held.object == "tea")
            .unwrap();
        assert_eq!(tea.valid_until.as_deref(), Some(LATER));
    }
    assert_eq!(b.import_jsonl(&there, &older).unwrap().facts, 0);
    assert_eq!(states(&b, &there), held);
}

#[test]
fn what_ended_in_the_export_does_not_end_what_replaced_it() {
    for first_is_the_proposal in [true, false] {
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (mut a, space) = open(from.path());
        a.set_propose_below(Some(0.6)).unwrap();
        let (tea, coffee) = if first_is_the_proposal {
            (fact("tea", 0.3), fact("coffee", 0.9))
        } else {
            (fact("tea", 0.9), fact("coffee", 0.3))
        };
        let (approved, ended) = if first_is_the_proposal {
            ("tea", "coffee")
        } else {
            ("coffee", "tea")
        };
        let older = say(&mut a, &space, "mark drinks tea", SAID);
        let newer = say(&mut a, &space, "mark drinks coffee now", LATER);
        if first_is_the_proposal {
            a.apply_facts(&space, older, &[tea]).unwrap();
            a.apply_facts(&space, newer, &[coffee]).unwrap();
        } else {
            a.apply_facts(&space, newer, &[coffee]).unwrap();
            a.apply_facts(&space, older, &[tea]).unwrap();
        }
        let (mut b, there) = open(to.path());
        b.import_jsonl(&there, &a.export_jsonl(&space).unwrap())
            .unwrap();
        a.facts_close(&space, id_of(&a, &space, ended), "gave it up")
            .unwrap();
        a.facts_approve(&space, id_of(&a, &space, approved))
            .unwrap();
        let later = a.export_jsonl(&space).unwrap();
        let report = b.import_jsonl(&there, &later).unwrap();
        assert_eq!((report.facts, report.facts_updated), (0, 2));
        assert_eq!(b.export_jsonl(&there).unwrap(), later);
        let current = b.facts_list(&there, false).unwrap();
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].object, approved);
    }
}

#[test]
fn an_approval_from_elsewhere_ends_the_older_fact_here() {
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut a, space) = open(from.path());
    a.set_propose_below(Some(0.6)).unwrap();
    let episode = say(&mut a, &space, "mark drinks cola now", LATER);
    a.apply_facts(&space, episode, &[fact("cola", 0.3)])
        .unwrap();
    let (mut b, there) = open(to.path());
    let own = say(&mut b, &there, "mark drinks tea", SAID);
    b.apply_facts(&there, own, &[fact("tea", 0.9)]).unwrap();
    b.import_jsonl(&there, &a.export_jsonl(&space).unwrap())
        .unwrap();
    assert_eq!(
        states(&b, &there),
        pairs(&[("cola", "proposed"), ("tea", "active")])
    );
    a.facts_approve(&space, id_of(&a, &space, "cola")).unwrap();
    let report = b
        .import_jsonl(&there, &a.export_jsonl(&space).unwrap())
        .unwrap();
    assert_eq!((report.facts, report.facts_updated), (0, 2));
    assert_eq!(
        states(&b, &there),
        pairs(&[("cola", "active"), ("tea", "closed")])
    );
}

#[test]
fn lines_given_twice_and_exports_joined_in_order_make_one_fact() {
    let (from, twice, joined) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let (mut a, space) = open(from.path());
    let episode = say(&mut a, &space, "mark drinks tea", SAID);
    a.apply_facts(&space, episode, &[fact("tea", 0.9)]).unwrap();
    let open_still = a.export_jsonl(&space).unwrap();
    a.facts_close(&space, id_of(&a, &space, "tea"), "gave it up")
        .unwrap();
    let ended = a.export_jsonl(&space).unwrap();

    let (mut b, there) = open(twice.path());
    for backup in [&open_still, &ended] {
        b.import_jsonl(&there, &format!("{backup}{backup}"))
            .unwrap();
        assert_eq!(states(&b, &there).len(), 1);
    }
    let (mut c, elsewhere) = open(joined.path());
    c.import_jsonl(&elsewhere, &format!("{open_still}{ended}"))
        .unwrap();
    assert_eq!(states(&c, &elsewhere), pairs(&[("tea", "closed")]));
}

#[test]
fn a_fact_declined_here_stays_declined_however_often_it_was_said_there() {
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut a, space) = open(from.path());
    a.set_propose_below(Some(0.6)).unwrap();
    let first = say(&mut a, &space, "mark drinks cola", SAID);
    a.apply_facts(&space, first, &[fact("cola", 0.3)]).unwrap();
    let (mut b, there) = open(to.path());
    b.import_jsonl(&there, &a.export_jsonl(&space).unwrap())
        .unwrap();
    b.facts_decline(&there, id_of(&b, &there, "cola"), "a joke")
        .unwrap();
    let cola = id_of(&a, &space, "cola");
    a.facts_approve(&space, cola).unwrap();
    a.facts_close(&space, cola, "a slip").unwrap();
    let second = say(&mut a, &space, "yes, mark does drink cola", SAID);
    a.apply_facts(&space, second, &[fact("cola", 0.9)]).unwrap();
    assert_eq!(
        states(&a, &space),
        pairs(&[("cola", "active"), ("cola", "closed")])
    );
    b.import_jsonl(&there, &a.export_jsonl(&space).unwrap())
        .unwrap();
    assert_eq!(states(&b, &there), pairs(&[("cola", "declined")]));
}

#[test]
fn a_link_returns_to_the_very_fact_it_was_made_for() {
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut a, space) = open(from.path());
    let first = say(&mut a, &space, "mark drinks tea and coffee", SAID);
    a.apply_facts(&space, first, &[fact("tea", 0.9)]).unwrap();
    let ended = id_of(&a, &space, "tea");
    let mood = ExtractedFact {
        predicate: "feels".into(),
        ..fact("cold", 0.9)
    };
    a.apply_facts(&space, first, &[mood]).unwrap();
    let cold = id_of(&a, &space, "cold");
    a.link_facts(&space, ended, cold, "derived_from", None, None)
        .unwrap();
    let before = a.export_jsonl(&space).unwrap();
    a.facts_close(&space, ended, "a slip").unwrap();
    let second = say(&mut a, &space, "yes, mark does drink tea", SAID);
    a.apply_facts(&space, second, &[fact("tea", 0.9)]).unwrap();
    let current = a
        .facts_list(&space, false)
        .unwrap()
        .into_iter()
        .find(|held| held.object == "tea")
        .unwrap()
        .fact_id;
    let old = a.import_jsonl(&space, &before).unwrap();
    assert_eq!((old.facts, old.links), (0, 0));
    assert!(a.fact_links(&space, current).unwrap().is_empty());

    a.link_facts(&space, current, ended, "supports", None, None)
        .unwrap();
    let backup = a.export_jsonl(&space).unwrap();
    let (mut b, there) = open(to.path());
    let report = b.import_jsonl(&there, &backup).unwrap();
    assert_eq!((report.facts, report.links), (3, 2));
    assert!(report.links_refused.is_empty());
    assert_eq!(b.export_jsonl(&there).unwrap(), backup);
}

#[test]
fn a_link_that_does_not_fit_is_left_out_and_the_rest_come() {
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut a, space) = open(from.path());
    let episode = say(&mut a, &space, "mark drinks tea and feels cold", SAID);
    let mood = ExtractedFact {
        predicate: "feels".into(),
        ..fact("cold", 0.9)
    };
    a.apply_facts(&space, episode, &[fact("tea", 0.9), mood])
        .unwrap();
    let (mut b, there) = open(to.path());
    b.import_jsonl(&there, &a.export_jsonl(&space).unwrap())
        .unwrap();
    let ends = |engine: &Engine, at: &auth::ScopedSpace| {
        (id_of(engine, at, "tea"), id_of(engine, at, "cold"))
    };
    let (tea, cold) = ends(&b, &there);
    b.link_facts(&there, cold, tea, "extends", None, None)
        .unwrap();
    let (tea, cold) = ends(&a, &space);
    a.link_facts(&space, tea, cold, "extends", None, None)
        .unwrap();
    a.link_facts(&space, tea, cold, "supports", None, None)
        .unwrap();
    let report = b
        .import_jsonl(&there, &a.export_jsonl(&space).unwrap())
        .unwrap();
    assert_eq!((report.links, report.links_refused.len()), (1, 1));
    assert!(report.links_refused[0].contains("cycle"));
}

#[test]
fn a_bad_fact_leaves_none_of_the_facts_behind() {
    let dir = tempfile::tempdir().unwrap();
    let (mut a, space) = open(dir.path());
    let episode = say(&mut a, &space, "mark drinks tea", SAID);
    a.apply_facts(&space, episode, &[fact("tea", 0.9)]).unwrap();
    let backup = a.export_jsonl(&space).unwrap();
    let to = tempfile::tempdir().unwrap();
    let (mut b, there) = open(to.path());
    let broken = backup
        .lines()
        .last()
        .unwrap()
        .replace("\"active\"", "\"lost\"");
    assert!(
        b.import_jsonl(&there, &format!("{backup}{broken}\n"))
            .is_err()
    );
    assert!(states(&b, &there).is_empty());
    assert_eq!(b.import_jsonl(&there, &backup).unwrap().facts, 1);
}

#[test]
fn tags_session_labels_and_links_come_back() {
    let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut a, space) = open(from.path());
    let episode = say(&mut a, &space, "mark drinks tea because of the cold", SAID);
    say(&mut a, &space, "an unlabelled note", SAID);
    a.tag_episode(&space, episode, &["winter", "drinks"])
        .unwrap();
    let labels = BTreeMap::from([("session_id".to_owned(), "s1".to_owned())]);
    a.set_episode_metadata(&space, episode, &labels).unwrap();
    let cold = ExtractedFact {
        subject: "mark".into(),
        predicate: "feels".into(),
        object: "cold".into(),
        confidence: 0.9,
    };
    a.apply_facts(&space, episode, &[fact("tea", 0.9), cold])
        .unwrap();
    let (tea, cold) = (id_of(&a, &space, "tea"), id_of(&a, &space, "cold"));
    a.link_facts(
        &space,
        tea,
        cold,
        "derived_from",
        Some(episode),
        Some("because of the cold"),
    )
    .unwrap();

    let backup = a.export_jsonl(&space).unwrap();
    let (mut b, there) = open(to.path());
    say(&mut b, &there, "something already here", LATER);
    let report = b.import_jsonl(&there, &backup).unwrap();
    assert_eq!((report.episodes, report.facts, report.links), (2, 2, 1));
    assert_eq!(
        b.tags_list(&there).unwrap(),
        a.tags_list(&space).unwrap(),
        "both tags, once each"
    );
    assert_eq!(b.scopes(&there).unwrap(), a.scopes(&space).unwrap());
    let link = &b.fact_links(&there, id_of(&b, &there, "tea")).unwrap()[0];
    assert_eq!(link.to_fact, id_of(&b, &there, "cold"));
    assert_eq!(link.quote.as_deref(), Some("because of the cold"));
    let original = &a.fact_links(&space, tea).unwrap()[0];
    assert_eq!(link.created_at, original.created_at);

    let again = b.import_jsonl(&there, &backup).unwrap();
    assert_eq!((again.episodes, again.facts, again.links), (0, 0, 0));
    assert_eq!(b.tags_list(&there).unwrap(), a.tags_list(&space).unwrap());

    let plain = backup
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|record| record["content"] == "an unlabelled note")
        .unwrap();
    assert!(plain.get("tags").is_none() && plain.get("metadata").is_none());
}

#[test]
fn malformed_tags_labels_and_links_are_refused_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, space) = open(dir.path());
    let episode = |extra: &str| {
        format!(r#"{{"type":"episode","kind":"note","content":"hello there",{extra}}}"#)
    };
    let link = r#"{"type":"link","kind":"supports","from":{"subject":"a"},"to":{"subject":"b"}}"#;
    for (line, named) in [
        (episode(r#""tags":"winter""#), "tags"),
        (episode(r#""tags":[1]"#), "tags"),
        (episode(r#""metadata":["s1"]"#), "metadata"),
        (episode(r#""metadata":{"session_id":7}"#), "metadata"),
        (link.to_owned(), "link"),
    ] {
        let refused = engine.import_jsonl(&space, &line).unwrap_err();
        assert!(
            matches!(&refused, SconeError::InvalidInput(why) if why.contains(named)),
            "{line}: {refused}"
        );
    }
}
