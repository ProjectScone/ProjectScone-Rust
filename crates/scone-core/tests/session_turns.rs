#![allow(clippy::unwrap_used)]
use std::collections::BTreeMap;

use scone_core::embed::HashEmbedder;
use scone_core::{ContextPack, Engine, RecallOpts, SconeError, auth};

fn open(dir: &std::path::Path) -> (Engine, auth::ScopedSpace) {
    let mut engine = Engine::open(dir, Box::new(HashEmbedder::new(256))).unwrap();
    let space = auth::resolve(&mut engine, "default", true).unwrap();
    (engine, space)
}

fn say(engine: &mut Engine, space: &auth::ScopedSpace, session: Option<&str>, text: &str) -> i64 {
    let (id, _) = engine
        .import_episode(
            space,
            "conversation",
            text,
            None,
            Some("2024-03-02T12:00:00.000Z"),
        )
        .unwrap();
    if let Some(session) = session {
        let labels = BTreeMap::from([("session_id".to_owned(), session.to_owned())]);
        engine.set_episode_metadata(space, id, &labels).unwrap();
    }
    id
}

fn asking(limit: usize, turns: usize) -> RecallOpts {
    RecallOpts {
        limit,
        session_turns: turns,
        lanes: vec!["text".into()],
        ..Default::default()
    }
}

fn texts(pack: &ContextPack) -> Vec<&str> {
    pack.items.iter().map(|item| item.text.as_str()).collect()
}

const TALK: [&str; 5] = [
    "Shall we plan the trip?",
    "Yes, which month suits you?",
    "The zeppelin hangar opens in June.",
    "Then June, because my sister visits in July.",
    "Good, I will book it.",
];

fn talk(engine: &mut Engine, space: &auth::ScopedSpace) -> Vec<i64> {
    TALK.iter()
        .enumerate()
        .map(|(n, turn)| {
            say(engine, space, Some("s2"), &format!("Unrelated line {n}."));
            say(engine, space, Some("s1"), turn)
        })
        .collect()
}

#[test]
fn the_turns_either_side_follow_the_recalled_one() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, space) = open(dir.path());
    talk(&mut engine, &space);
    let alone = engine
        .recall(&space, "zeppelin hangar", &asking(1, 0))
        .unwrap();
    assert_eq!(texts(&alone), [TALK[2]]);
    assert!(alone.session_turns.is_none());

    let one = engine
        .recall(&space, "zeppelin hangar", &asking(1, 1))
        .unwrap();
    assert_eq!(texts(&one), [TALK[2], TALK[1], TALK[3]]);
    assert_eq!(
        (one.items[1].score, one.items[1].similarity),
        (0.0, None),
        "read, not ranked"
    );
    assert_eq!(
        one.returned_bytes,
        texts(&one).iter().map(|text| text.len()).sum::<usize>()
    );
    let trace = one.session_turns.unwrap();
    assert_eq!((trace.seeds, trace.found, trace.added), (1, 2, 2));
    assert_eq!((trace.moved, trace.short, trace.no_session), (0, 0, 0));

    let wide = engine
        .recall(&space, "zeppelin hangar", &asking(1, 3))
        .unwrap();
    assert_eq!(
        texts(&wide),
        [TALK[2], TALK[0], TALK[1], TALK[3], TALK[4]],
        "the whole session, and nothing of the other one"
    );
    assert_eq!(wide.session_turns.unwrap().short, 2);
}

#[test]
fn a_neighbour_the_search_also_found_moves_up_and_shows_once() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, space) = open(dir.path());
    say(&mut engine, &space, Some("s1"), "zeppelin zeppelin hangar");
    say(
        &mut engine,
        &space,
        Some("s1"),
        "a reply that names the zeppelin once among many other plain words",
    );
    say(&mut engine, &space, Some("s2"), "another zeppelin entirely");
    let plain = engine.recall(&space, "zeppelin", &asking(3, 0)).unwrap();
    let ranked: Vec<i64> = plain.items.iter().map(|item| item.episode_id).collect();
    assert_eq!(ranked.len(), 3);
    assert_eq!(ranked[2], 2, "the reply ranks last on its own");

    let pack = engine.recall(&space, "zeppelin", &asking(3, 1)).unwrap();
    let shown: Vec<i64> = pack.items.iter().map(|item| item.episode_id).collect();
    let place = shown.iter().position(|id| *id == 1).unwrap();
    assert_eq!(shown[place + 1], 2);
    assert_eq!(shown.len(), 3);
    assert!(
        pack.items[place + 1].score > 0.0,
        "it keeps its own ranking"
    );
    let trace = pack.session_turns.unwrap();
    assert_eq!((trace.added, trace.moved), (0, 1));
}

#[test]
fn a_neighbour_outside_the_filters_keeps_its_place_and_stays_out() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, space) = open(dir.path());
    let ids = talk(&mut engine, &space);
    for id in [ids[0], ids[2], ids[3]] {
        engine.tag_episode(&space, id, &["trip"]).unwrap();
    }
    let tagged = RecallOpts {
        tags: vec!["Trip".into()],
        ..asking(1, 1)
    };
    let pack = engine.recall(&space, "zeppelin hangar", &tagged).unwrap();
    assert_eq!(texts(&pack), [TALK[2], TALK[3]]);

    let quiet = RecallOpts {
        exclude: vec!["sister".into()],
        ..asking(1, 1)
    };
    let pack = engine.recall(&space, "zeppelin hangar", &quiet).unwrap();
    assert_eq!(texts(&pack), [TALK[2], TALK[1]]);

    say(&mut engine, &space, Some("s1"), "A closing note.");
    let other = auth::resolve(&mut engine, "elsewhere", true).unwrap();
    say(&mut engine, &other, Some("s1"), "The other space's line.");
    let last = engine
        .recall(&space, "closing note", &asking(1, 4))
        .unwrap();
    assert!(!texts(&last).contains(&"The other space's line."));
}

#[test]
fn a_neighbour_from_outside_the_dates_or_the_source_stays_out() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, space) = open(dir.path());
    let labels = BTreeMap::from([("session_id".to_owned(), "s1".to_owned())]);
    for (text, source, day) in [
        ("The day before.", "chat/a", "2024-03-01T12:00:00.000Z"),
        ("The zeppelin hangar.", "chat/a", "2024-03-02T12:00:00.000Z"),
        ("The day after.", "chat/b", "2024-03-03T12:00:00.000Z"),
    ] {
        let (id, _) = engine
            .import_episode(&space, "conversation", text, Some(source), Some(day))
            .unwrap();
        engine.set_episode_metadata(&space, id, &labels).unwrap();
    }
    let dated = |since: Option<&str>, until: Option<&str>, prefix: Option<&str>| RecallOpts {
        since: since.map(String::from),
        until: until.map(String::from),
        source_prefix: prefix.map(String::from),
        ..asking(1, 1)
    };
    let noon = "2024-03-02T12:00:00.000Z";
    for (opts, expected) in [
        (
            dated(None, None, None),
            vec!["The zeppelin hangar.", "The day before.", "The day after."],
        ),
        (
            dated(Some(noon), None, None),
            vec!["The zeppelin hangar.", "The day after."],
        ),
        (
            dated(None, Some(noon), None),
            vec!["The zeppelin hangar.", "The day before."],
        ),
        (
            dated(None, None, Some("chat/a")),
            vec!["The zeppelin hangar.", "The day before."],
        ),
    ] {
        let pack = engine.recall(&space, "zeppelin", &opts).unwrap();
        assert_eq!(texts(&pack), expected);
    }
}

#[test]
fn what_could_not_be_brought_is_counted() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, space) = open(dir.path());
    say(&mut engine, &space, None, "A lone zeppelin note.");
    let pack = engine.recall(&space, "zeppelin", &asking(1, 2)).unwrap();
    let trace = pack.session_turns.unwrap();
    assert_eq!((trace.seeds, trace.no_session, trace.found), (0, 1, 0));
    assert_eq!(pack.items.len(), 1);

    say(&mut engine, &space, Some("s1"), "The gondola question.");
    let long = "Sentence about ballast and rigging in the shed. ".repeat(120);
    say(&mut engine, &space, Some("s1"), &long);
    let pack = engine.recall(&space, "gondola", &asking(1, 1)).unwrap();
    assert_eq!(pack.items.len(), 3, "a long neighbour's first two passages");
    let trace = pack.session_turns.unwrap();
    assert_eq!((trace.found, trace.added, trace.shortened), (1, 2, 1));
    assert_eq!(trace.short, 1);

    for n in 0..100 {
        say(
            &mut engine,
            &space,
            Some("s3"),
            &format!("Filler line {n}."),
        );
    }
    say(&mut engine, &space, Some("s1"), "The propeller answer.");
    let pack = engine.recall(&space, "propeller", &asking(1, 1)).unwrap();
    let trace = pack.session_turns.unwrap();
    assert_eq!((trace.found, trace.short), (0, 2), "too far back to look");
}

#[test]
fn only_so_many_recalled_turns_are_looked_around() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, space) = open(dir.path());
    for n in 0..25 {
        say(
            &mut engine,
            &space,
            Some(&format!("s{n}")),
            &format!("zeppelin report number {n}"),
        );
        say(
            &mut engine,
            &space,
            Some(&format!("s{n}")),
            &format!("reply {n}"),
        );
    }
    let pack = engine.recall(&space, "zeppelin", &asking(25, 1)).unwrap();
    let trace = pack.session_turns.unwrap();
    assert_eq!((trace.seeds, trace.not_looked, trace.added), (20, 5, 20));
    assert_eq!(pack.items.len(), 45);
}

#[test]
fn a_byte_budget_keeps_a_turn_beside_its_neighbours() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, space) = open(dir.path());
    talk(&mut engine, &space);
    let opts = RecallOpts {
        budget_bytes: Some(TALK[2].len() + TALK[1].len()),
        ..asking(5, 1)
    };
    let pack = engine.recall(&space, "zeppelin hangar", &opts).unwrap();
    assert_eq!(texts(&pack), [TALK[2], TALK[1]]);
}

#[test]
fn more_turns_than_the_most_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (mut engine, space) = open(dir.path());
    talk(&mut engine, &space);
    assert!(engine.recall(&space, "zeppelin", &asking(1, 4)).is_ok());
    let refused = engine
        .recall(&space, "zeppelin", &asking(1, 5))
        .unwrap_err();
    assert!(
        matches!(&refused, SconeError::InvalidInput(why) if why.contains("session_turns")),
        "{refused}"
    );
}
