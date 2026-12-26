use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::auth::ScopedSpace;
use crate::error::{Result, SconeError};
use crate::phrases::Phrases;
use crate::recall::{Narrowing, RecallItem};
use crate::{Engine, RecallOpts};

pub const MAX_RADIUS: usize = 4;
pub const MAX_SEEDS: usize = 20;
pub const REACH: i64 = 100;
pub const MAX_TURN_CHUNKS: usize = 2;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionTurnsTrace {
    pub radius: usize,
    pub seeds: usize,
    pub found: usize,
    pub added: usize,
    pub moved: usize,
    pub not_looked: usize,
    pub no_session: usize,
    pub short: usize,
    pub shortened: usize,
}

impl SessionTurnsTrace {
    pub fn json(&self) -> Value {
        json!({
            "radius": self.radius, "seeds": self.seeds, "found": self.found,
            "added": self.added, "moved": self.moved, "not_looked": self.not_looked,
            "no_session": self.no_session, "short": self.short, "shortened": self.shortened,
        })
    }

    pub fn why(&self) -> String {
        format!(
            "{} passage(s) added and {} moved up beside {} recalled turn(s); {} named no session",
            self.added, self.moved, self.seeds, self.no_session
        )
    }
}

fn side_sql(after: bool) -> String {
    format!(
        "SELECT e.id FROM episodes e JOIN episode_metadata m ON m.episode_id = e.id
         WHERE e.id BETWEEN ?1 AND ?2 AND +e.space_id = ?3 AND e.kind = ?4
           AND json_extract(m.metadata, '$.session_id') = ?5
         ORDER BY e.id {} LIMIT ?6",
        if after { "ASC" } else { "DESC" }
    )
}

pub(crate) fn check(radius: usize) -> Result<()> {
    if radius > MAX_RADIUS {
        return Err(SconeError::InvalidInput(format!(
            "session_turns must be 0..={MAX_RADIUS}, got {radius}"
        )));
    }
    Ok(())
}

impl Engine {
    pub(crate) fn with_session_turns(
        &self,
        space: &ScopedSpace,
        items: Vec<RecallItem>,
        opts: &RecallOpts,
        narrowing: &Narrowing,
    ) -> Result<(Vec<RecallItem>, SessionTurnsTrace)> {
        let mut trace = SessionTurnsTrace {
            radius: opts.session_turns,
            ..Default::default()
        };
        let mut recalled: Vec<i64> = Vec::new();
        for item in &items {
            if !recalled.contains(&item.episode_id) {
                recalled.push(item.episode_id);
            }
        }
        trace.not_looked = recalled.len().saturating_sub(MAX_SEEDS);
        recalled.truncate(MAX_SEEDS);

        let phrases = Phrases::new(&opts.require, &opts.exclude);
        let mut found: HashSet<i64> = HashSet::new();
        let mut long: HashSet<i64> = HashSet::new();
        let mut brought: HashMap<i64, Vec<RecallItem>> = HashMap::new();
        for seed in recalled {
            let Some((kind, session)) = self.session_of(seed)? else {
                trace.no_session += 1;
                continue;
            };
            trace.seeds += 1;
            let mut before = self.side(space, seed, &kind, &session, opts.session_turns, false)?;
            let after = self.side(space, seed, &kind, &session, opts.session_turns, true)?;
            trace.short += [&before, &after]
                .iter()
                .filter(|side| side.len() < opts.session_turns)
                .count();
            before.reverse();
            let mut turns = Vec::new();
            for neighbour in before.into_iter().chain(after) {
                if !self.admits(neighbour, narrowing)? {
                    continue;
                }
                found.insert(neighbour);
                let (passages, whole) = self.first_passages(neighbour)?;
                if !whole {
                    long.insert(neighbour);
                }
                turns.extend(
                    passages
                        .into_iter()
                        .filter(|passage| phrases.check(&passage.text).is_none()),
                );
            }
            brought.insert(seed, turns);
        }
        trace.found = found.len();
        trace.shortened = long.len();

        let mut ranked: HashMap<i64, RecallItem> = items
            .iter()
            .map(|item| (item.chunk_id, item.clone()))
            .collect();
        let mut seen: HashSet<i64> = HashSet::new();
        let mut merged = Vec::with_capacity(items.len());
        for item in items {
            let seed = item.episode_id;
            if seen.insert(item.chunk_id) {
                merged.push(item);
            }
            for turn in brought.get(&seed).into_iter().flatten() {
                if !seen.insert(turn.chunk_id) {
                    continue;
                }
                match ranked.remove(&turn.chunk_id) {
                    Some(own) => {
                        trace.moved += 1;
                        merged.push(own);
                    }
                    None => {
                        trace.added += 1;
                        merged.push(turn.clone());
                    }
                }
            }
        }
        Ok((merged, trace))
    }

    fn session_of(&self, episode_id: i64) -> Result<Option<(String, String)>> {
        let row = self.conn.query_row(
            "SELECT e.kind, json_extract(m.metadata, '$.session_id')
             FROM episodes e JOIN episode_metadata m ON m.episode_id = e.id WHERE e.id = ?1",
            [episode_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        );
        match row {
            Ok((kind, session)) => Ok(session.filter(|s| !s.is_empty()).map(|s| (kind, s))),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(SconeError::Db(e)),
        }
    }

    fn side(
        &self,
        space: &ScopedSpace,
        seed: i64,
        kind: &str,
        session: &str,
        radius: usize,
        after: bool,
    ) -> Result<Vec<i64>> {
        let (first, last) = if after {
            (seed + 1, seed + REACH)
        } else {
            (seed - REACH, seed - 1)
        };
        let mut stmt = self.conn.prepare_cached(&side_sql(after))?;
        let rows = stmt.query_map(
            rusqlite::params![first, last, space.id(), kind, session, radius as i64],
            |r| r.get(0),
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
    }

    fn admits(&self, episode_id: i64, narrowing: &Narrowing) -> Result<bool> {
        let id: [rusqlite::types::Value; 1] = [episode_id.into()];
        Ok(self.conn.query_row(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM episodes e WHERE e.id = ?1{})",
                narrowing.sql
            ),
            rusqlite::params_from_iter(id.iter().chain(&narrowing.params)),
            |r| r.get(0),
        )?)
    }

    fn first_passages(&self, episode_id: i64) -> Result<(Vec<RecallItem>, bool)> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT c.id, c.start_byte, c.end_byte, e.content, e.source, e.created_at
             FROM chunks c JOIN episodes e ON e.id = c.episode_id
             WHERE c.episode_id = ?1 ORDER BY c.pos LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![episode_id, MAX_TURN_CHUNKS as i64 + 1],
            |r| {
                let (start, end): (i64, i64) = (r.get(1)?, r.get(2)?);
                let content: String = r.get(3)?;
                Ok(RecallItem {
                    chunk_id: r.get(0)?,
                    episode_id,
                    text: content
                        .get(start as usize..end as usize)
                        .unwrap_or_default()
                        .to_owned(),
                    score: 0.0,
                    similarity: None,
                    source: r.get(4)?,
                    created_at: r.get(5)?,
                })
            },
        )?;
        let mut passages = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let whole = passages.len() <= MAX_TURN_CHUNKS;
        passages.truncate(MAX_TURN_CHUNKS);
        Ok((passages, whole))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::embed::HashEmbedder;

    #[test]
    fn a_side_is_read_by_id_and_never_by_walking_the_space() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path(), Box::new(HashEmbedder::new(8))).unwrap();
        for after in [false, true] {
            let steps: Vec<String> = engine
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {}", side_sql(after)))
                .unwrap()
                .query_map(rusqlite::params![1, 100, 1, "note", "s1", 1], |r| r.get(3))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert!(
                steps[0].contains("rowid>? AND rowid<?"),
                "after={after}: {steps:?}"
            );
            assert!(!steps.iter().any(|step| step.contains("TEMP B-TREE")));
        }
    }
}
