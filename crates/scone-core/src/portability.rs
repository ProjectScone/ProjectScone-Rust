//! Export/import (spec §8): your memory is portable, full stop.
//!
//! JSONL, one self-describing record per line. Fact provenance crosses
//! stores via episode content hashes (ids are store-local; hashes are
//! identity), and every importer path is idempotent — re-importing an
//! export is a no-op, never a duplication (memory/bugs.md P-5).

use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::{Connection, Transaction};
use serde_json::Value;

use crate::Engine;
use crate::auth::ScopedSpace;
use crate::distill::settle_active_fact;
use crate::error::{Result, SconeError};

const STATUSES: [&str; 5] = ["active", "closed", "expired", "proposed", "declined"];
const NAMED_BY: [&str; 4] = ["subject", "predicate", "object", "valid_from"];

#[derive(Debug, Default)]
pub struct ImportReport {
    pub episodes: usize,
    pub deduplicated: usize,
    pub facts: usize,
    pub facts_updated: usize,
    pub aliases: usize,
    pub links: usize,
    pub links_refused: Vec<String>,
}

enum Change {
    Added,
    Updated,
    Kept,
}

struct Active {
    id: i64,
    entity: i64,
    predicate: String,
    valid_from: String,
}

type FactKey = (i64, String);

fn invalid(why: String) -> SconeError {
    SconeError::InvalidInput(why)
}

fn moves_on(here: &str, recorded: &str) -> bool {
    matches!(
        (here, recorded),
        ("proposed", "active" | "closed" | "expired" | "declined")
            | ("active", "closed" | "expired")
    )
}

fn tags_of(record: &Value) -> Result<Vec<&str>> {
    match &record["tags"] {
        Value::Null => Ok(Vec::new()),
        Value::Array(tags) => tags
            .iter()
            .map(|tag| {
                tag.as_str()
                    .ok_or_else(|| invalid(format!("tags must be strings, got {tag}")))
            })
            .collect(),
        other => Err(invalid(format!("tags must be a list, got {other}"))),
    }
}

fn metadata_of(record: &Value) -> Result<BTreeMap<String, String>> {
    match &record["metadata"] {
        Value::Null => Ok(BTreeMap::new()),
        Value::Object(fields) => fields
            .iter()
            .map(|(key, value)| match value.as_str() {
                Some(text) => Ok((key.clone(), text.to_owned())),
                None => Err(invalid(format!("metadata {key:?} must be a string"))),
            })
            .collect(),
        other => Err(invalid(format!("metadata must be an object, got {other}"))),
    }
}

fn fact_key(named: &Value) -> Result<FactKey> {
    let id = named["fact_id"]
        .as_i64()
        .ok_or_else(|| invalid("link end missing fact_id".into()))?;
    let fields = NAMED_BY
        .iter()
        .map(|field| {
            named[*field]
                .as_str()
                .ok_or_else(|| invalid(format!("link end missing {field}")))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((id, serde_json::json!(fields).to_string()))
}

fn episode_by_hash(
    conn: &Connection,
    space: &ScopedSpace,
    hash: &str,
    hash_to_id: &HashMap<String, i64>,
) -> Result<Option<i64>> {
    if let Some(id) = hash_to_id.get(hash) {
        return Ok(Some(*id));
    }
    match conn.query_row(
        "SELECT id FROM episodes WHERE space_id = ?1 AND hash = ?2",
        rusqlite::params![space.id(), hash],
        |r| r.get(0),
    ) {
        Ok(id) => Ok(Some(id)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(SconeError::Db(e)),
    }
}

fn row_of(
    tx: &Transaction<'_>,
    space: &ScopedSpace,
    entity: i64,
    [predicate, object, valid_from]: [&str; 3],
    matched: &HashSet<i64>,
) -> Result<Option<(i64, String)>> {
    let rows = tx
        .prepare_cached(
            "SELECT id, status FROM facts
             WHERE space_id = ?1 AND subject_entity = ?2 AND predicate = ?3
               AND object = ?4 AND valid_from = ?5 ORDER BY id",
        )?
        .query_map(
            rusqlite::params![space.id(), entity, predicate, object, valid_from],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
    let unmatched = rows.iter().find(|(id, _)| !matched.contains(id));
    let standing = rows
        .last()
        .filter(|(_, status)| !["closed", "expired"].contains(&status.as_str()));
    Ok(unmatched.or(standing).cloned())
}

impl Engine {
    /// Export one space as JSONL: episodes with their tags and metadata,
    /// entity aliases, facts (with full interval history and hash-based
    /// provenance), then the links between facts.
    pub fn export_jsonl(&self, space: &ScopedSpace) -> Result<String> {
        let mut out = String::new();
        let mut stmt = self.conn.prepare(
            "SELECT e.kind, e.content, e.source, e.created_at, e.hash,
                    (SELECT json_group_array(name) FROM
                       (SELECT t.name FROM episode_tags et JOIN tags t ON t.id = et.tag_id
                        WHERE et.episode_id = e.id ORDER BY t.name)),
                    (SELECT m.metadata FROM episode_metadata m WHERE m.episode_id = e.id)
             FROM episodes e WHERE e.space_id = ?1 ORDER BY e.id",
        )?;
        let rows = stmt.query_map([space.id()], |r| {
            let record = serde_json::json!({
                "type": "episode",
                "kind": r.get::<_, String>(0)?,
                "content": r.get::<_, String>(1)?,
                "source": r.get::<_, Option<String>>(2)?,
                "created_at": r.get::<_, String>(3)?,
                "hash": r.get::<_, String>(4)?,
            });
            Ok((
                record,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })?;
        for row in rows {
            let (mut record, tags, metadata) = row?;
            for (name, stored) in [
                ("tags", tags),
                ("metadata", metadata.unwrap_or_else(|| "{}".into())),
            ] {
                if stored != "[]" && stored != "{}" {
                    record[name] = serde_json::from_str(&stored)
                        .map_err(|e| SconeError::Index(format!("stored {name}: {e}")))?;
                }
            }
            out.push_str(&record.to_string());
            out.push('\n');
        }
        let mut stmt = self.conn.prepare(
            "SELECT a.alias, en.canonical FROM entity_aliases a
             JOIN entities en ON en.id = a.entity_id ORDER BY a.alias",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(serde_json::json!({
                "type": "alias",
                "alias": r.get::<_, String>(0)?,
                "canonical": r.get::<_, String>(1)?,
            }))
        })?;
        for row in rows {
            out.push_str(&row?.to_string());
            out.push('\n');
        }
        let mut stmt = self.conn.prepare(
            "SELECT en.canonical, f.predicate, f.object, f.confidence, f.valid_from,
                    f.valid_until, f.status, f.status_reason,
                    (SELECT json_group_array(e.hash) FROM fact_provenance fp
                     JOIN episodes e ON e.id = fp.episode_id WHERE fp.fact_id = f.id),
                    f.excluded_reason, f.id
             FROM facts f JOIN entities en ON en.id = f.subject_entity
             WHERE f.space_id = ?1 ORDER BY f.id",
        )?;
        let rows = stmt.query_map([space.id()], |r| {
            let provenance: String = r.get(8)?;
            let excluded_reason: Option<String> = r.get(9)?;
            let mut record = serde_json::json!({
                "type": "fact",
                "fact_id": r.get::<_, i64>(10)?,
                "subject": r.get::<_, String>(0)?,
                "predicate": r.get::<_, String>(1)?,
                "object": r.get::<_, String>(2)?,
                "confidence": r.get::<_, f64>(3)?,
                "valid_from": r.get::<_, String>(4)?,
                "valid_until": r.get::<_, Option<String>>(5)?,
                "status": r.get::<_, String>(6)?,
                "status_reason": r.get::<_, Option<String>>(7)?,
                "provenance_hashes": serde_json::from_str::<serde_json::Value>(&provenance)
                    .unwrap_or_else(|_| serde_json::json!([])),
            });
            // Only an excluded fact carries the field, so every other
            // record reads exactly as it did.
            if let Some(reason) = excluded_reason {
                record["excluded_reason"] = reason.into();
            }
            Ok(record)
        })?;
        for row in rows {
            out.push_str(&row?.to_string());
            out.push('\n');
        }
        let mut stmt = self.conn.prepare(
            "SELECT l.kind, l.created_at, l.quote,
                    (SELECT e.hash FROM episodes e WHERE e.id = l.source_episode_id),
                    f.id, a.canonical, f.predicate, f.object, f.valid_from,
                    g.id, b.canonical, g.predicate, g.object, g.valid_from
             FROM fact_links l
             JOIN facts f ON f.id = l.from_fact JOIN entities a ON a.id = f.subject_entity
             JOIN facts g ON g.id = l.to_fact JOIN entities b ON b.id = g.subject_entity
             WHERE l.space_id = ?1 ORDER BY l.id",
        )?;
        let rows = stmt.query_map([space.id()], |r| {
            let end = |first: usize| -> rusqlite::Result<Value> {
                let mut named = serde_json::json!({"fact_id": r.get::<_, i64>(first)?});
                for (n, field) in NAMED_BY.iter().enumerate() {
                    named[*field] = r.get::<_, String>(first + 1 + n)?.into();
                }
                Ok(named)
            };
            Ok(serde_json::json!({
                "type": "link",
                "kind": r.get::<_, String>(0)?,
                "created_at": r.get::<_, String>(1)?,
                "quote": r.get::<_, Option<String>>(2)?,
                "source_hash": r.get::<_, Option<String>>(3)?,
                "from": end(4)?,
                "to": end(9)?,
            }))
        })?;
        for row in rows {
            out.push_str(&row?.to_string());
            out.push('\n');
        }
        Ok(out)
    }

    /// Import JSONL produced by [`Engine::export_jsonl`]. Idempotent.
    pub fn import_jsonl(&mut self, space: &ScopedSpace, data: &str) -> Result<ImportReport> {
        let mut report = ImportReport::default();
        let mut records = Vec::new();
        for (n, line) in data.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let value: serde_json::Value = serde_json::from_str(line)
                .map_err(|e| SconeError::InvalidInput(format!("line {}: not JSON: {e}", n + 1)))?;
            records.push(value);
        }
        // Pass 1: episodes (dedup via UNIQUE(space, hash) as always).
        let mut hash_to_id: HashMap<String, i64> = HashMap::new();
        for record in &records {
            if record["type"] == "episode" {
                let content = record["content"].as_str().unwrap_or_default();
                let tags = tags_of(record)?;
                let metadata = metadata_of(record)?;
                let kind = record["kind"].as_str().unwrap_or("note");
                let outcome = self.import_episode(
                    space,
                    kind,
                    content,
                    record["source"].as_str(),
                    record["created_at"].as_str(),
                )?;
                let (id, fresh) = outcome;
                if fresh {
                    report.episodes += 1;
                } else {
                    report.deduplicated += 1;
                }
                if !tags.is_empty() {
                    self.tag_episode(space, id, &tags)?;
                }
                if !metadata.is_empty() {
                    self.set_episode_metadata(space, id, &metadata)?;
                }
                hash_to_id.insert(blake3::hash(content.as_bytes()).to_hex().to_string(), id);
            }
        }
        for record in records.iter().filter(|record| record["type"] == "alias") {
            let (Some(alias), Some(canonical)) =
                (record["alias"].as_str(), record["canonical"].as_str())
            else {
                continue;
            };
            let existed: i64 = self.conn.query_row(
                "SELECT count(*) FROM entity_aliases WHERE alias = ?1",
                [alias],
                |r| r.get(0),
            )?;
            self.add_entity_alias(alias, canonical)?;
            if existed == 0 {
                report.aliases += 1;
            }
        }
        let fact_ids = self.import_facts(space, &records, &hash_to_id, &mut report)?;
        for record in records.iter().filter(|record| record["type"] == "link") {
            self.import_link(space, record, &hash_to_id, &fact_ids, &mut report)?;
        }
        Ok(report)
    }
}

impl Engine {
    fn import_facts(
        &mut self,
        space: &ScopedSpace,
        records: &[Value],
        hash_to_id: &HashMap<String, i64>,
        report: &mut ImportReport,
    ) -> Result<HashMap<FactKey, i64>> {
        let tx = self.conn.transaction()?;
        let mut read: HashSet<String> = HashSet::new();
        let mut matched: HashSet<i64> = HashSet::new();
        let mut fact_ids: HashMap<FactKey, i64> = HashMap::new();
        let mut activated: Vec<Active> = Vec::new();
        for record in records.iter().filter(|record| record["type"] == "fact") {
            if !read.insert(record.to_string()) {
                continue;
            }
            let (fact, change) = place_fact(&tx, space, record, hash_to_id, &matched)?;
            matched.insert(fact.id);
            if record["fact_id"].is_i64() {
                fact_ids.insert(fact_key(record)?, fact.id);
            }
            match change {
                Change::Added => report.facts += 1,
                Change::Updated => report.facts_updated += 1,
                Change::Kept => continue,
            }
            if record["status"] == "active" {
                activated.push(fact);
            }
        }
        for fact in activated {
            let active: bool = tx.query_row(
                "SELECT status = 'active' FROM facts WHERE id = ?1",
                [fact.id],
                |r| r.get(0),
            )?;
            if active {
                report.facts_updated += settle_active_fact(
                    &tx,
                    space.id(),
                    fact.entity,
                    &fact.predicate,
                    fact.id,
                    &fact.valid_from,
                )?;
            }
        }
        tx.commit()?;
        Ok(fact_ids)
    }

    fn import_link(
        &mut self,
        space: &ScopedSpace,
        record: &Value,
        hash_to_id: &HashMap<String, i64>,
        fact_ids: &HashMap<FactKey, i64>,
        report: &mut ImportReport,
    ) -> Result<()> {
        let kind = record["kind"]
            .as_str()
            .ok_or_else(|| invalid("link record missing kind".into()))?;
        let end = |name: &str| -> Result<i64> {
            fact_ids
                .get(&fact_key(&record[name])?)
                .copied()
                .ok_or_else(|| {
                    invalid(format!(
                        "link names a fact this export does not hold: {}",
                        record[name]
                    ))
                })
        };
        let (from, to) = (end("from")?, end("to")?);
        if self.find_link(space, from, to, kind)?.is_some() {
            return Ok(());
        }
        let source = match record["source_hash"].as_str() {
            Some(hash) => episode_by_hash(&self.conn, space, hash, hash_to_id)?,
            None => None,
        };
        match self.link_facts(space, from, to, kind, source, record["quote"].as_str()) {
            Ok(link) => {
                report.links += 1;
                if let Some(created_at) = record["created_at"].as_str() {
                    self.conn.execute(
                        "UPDATE fact_links SET created_at = ?1 WHERE id = ?2",
                        rusqlite::params![created_at, link.link_id],
                    )?;
                }
                Ok(())
            }
            Err(SconeError::InvalidInput(why)) => {
                report.links_refused.push(why);
                Ok(())
            }
            Err(other) => Err(other),
        }
    }
}

fn place_fact(
    tx: &Transaction<'_>,
    space: &ScopedSpace,
    record: &Value,
    hash_to_id: &HashMap<String, i64>,
    matched: &HashSet<i64>,
) -> Result<(Active, Change)> {
    let field = |key: &str| -> Result<&str> {
        record[key]
            .as_str()
            .ok_or_else(|| SconeError::InvalidInput(format!("fact record missing {key}")))
    };
    let subject = field("subject")?;
    let predicate = field("predicate")?;
    let object = field("object")?;
    let valid_from = field("valid_from")?;
    let status = field("status")?;
    if !STATUSES.contains(&status) {
        return Err(invalid(format!(
            "fact status {status:?} is not one of {}",
            STATUSES.join("/")
        )));
    }
    let confidence = record["confidence"].as_f64().unwrap_or(0.5);
    let valid_until = record["valid_until"].as_str();
    let status_reason = record["status_reason"].as_str();
    let excluded_reason = record["excluded_reason"].as_str();

    // Resolve provenance hashes to local episode ids before writing —
    // a fact without provenance would violate I4.
    let mut episode_ids = Vec::new();
    if let Some(hashes) = record["provenance_hashes"].as_array() {
        for h in hashes.iter().filter_map(|h| h.as_str()) {
            episode_ids.extend(episode_by_hash(tx, space, h, hash_to_id)?);
        }
    }
    if episode_ids.is_empty() {
        return Err(SconeError::InvalidInput(format!(
            "fact ({subject} {predicate} {object}) references no importable \
                 episode; import episodes first (I4)"
        )));
    }

    let entity_id: i64 = {
        let canonical = subject.trim().to_lowercase();
        tx.execute(
            "INSERT OR IGNORE INTO entities (canonical) VALUES (?1)",
            [&canonical],
        )?;
        tx.query_row(
            "SELECT id FROM entities WHERE canonical = ?1",
            [&canonical],
            |r| r.get(0),
        )?
    };
    let placed = |id: i64| Active {
        id,
        entity: entity_id,
        predicate: predicate.to_owned(),
        valid_from: valid_from.to_owned(),
    };
    let here = row_of(
        tx,
        space,
        entity_id,
        [predicate, object, valid_from],
        matched,
    )?;
    if let Some((id, held)) = here {
        if !moves_on(&held, status) {
            return Ok((placed(id), Change::Kept));
        }
        tx.execute(
            "UPDATE facts SET status = ?1, valid_until = ?2, status_reason = ?3
                 WHERE id = ?4",
            rusqlite::params![status, valid_until, status_reason, id],
        )?;
        return Ok((placed(id), Change::Updated));
    }
    tx.execute(
        "INSERT INTO facts (space_id, subject_entity, predicate, object, confidence,
                                valid_from, valid_until, status, status_reason, excluded_reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        rusqlite::params![
            space.id(),
            entity_id,
            predicate,
            object,
            confidence,
            valid_from,
            valid_until,
            status,
            status_reason,
            excluded_reason
        ],
    )?;
    let fact_id = tx.last_insert_rowid();
    for episode_id in episode_ids {
        tx.execute(
            "INSERT OR IGNORE INTO fact_provenance (fact_id, episode_id) VALUES (?1, ?2)",
            rusqlite::params![fact_id, episode_id],
        )?;
    }
    Ok((placed(fact_id), Change::Added))
}
