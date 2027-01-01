//! A stand-in for the database, for a test: collections of documents kept
//! in memory behind the calls the brain's client makes of the real one.
//!
//! It answers what a test of sessions and settings needs: whether a
//! collection is there, making and dropping one, writing (a document whose
//! `_id` is taken is a conflict, as it is to the database), reading, replacing,
//! patching and deleting a document by its id, a collection's retention, which it keeps
//! and never acts on, the values a field has, and a query or a delete by
//! one, whose filter is on fields by name or path (equal, or `$gt`, `$gte`,
//! `$lt`, `$lte`, `$ne`, `$in`, with two timestamps compared as the times
//! they are, and an `$or` of such) and whose answer is in the order of
//! writing, or their number. It sorts nothing
//! and pages nothing: a test that needs either is a test of the query, and
//! has a server of its own.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::WardsonDbClient;

#[derive(Clone, Default)]
pub(crate) struct MemDb {
    collections: Arc<Mutex<BTreeMap<String, Vec<Value>>>>,
    /// The collections that answer 500 to everything, for a test of what a
    /// failed round trip does.
    failing: Arc<Mutex<Vec<String>>>,
    /// The calls answered 500 so far.
    refused: Arc<Mutex<u64>>,
    /// Collections whose calls are let through and then answered 500, by
    /// count: how many more are let through, how many after them fail.
    failing_some: Arc<Mutex<Vec<(String, u64, u64)>>>,
    /// Collections whose documents cannot be written, and are read all the
    /// same.
    full: Arc<Mutex<Vec<String>>>,
    /// The collections with a retention, and the field it goes by.
    retentions: Arc<Mutex<BTreeMap<String, String>>>,
    written: Arc<Mutex<u64>>,
}

fn data(value: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"ok": true, "meta": {}, "data": value}))
}

/// Whether `held`, a document's field, is what a filter wants of it.
fn wanted(held: Option<&Value>, want: &Value) -> bool {
    let operators = want.as_object().filter(|object| !object.is_empty() && object.keys().all(|key| key.starts_with('$')));
    let Some(operators) = operators else { return held == Some(want) };
    let Some(held) = held else { return false };
    let order = |other: &Value| -> Option<std::cmp::Ordering> {
        match (held, other) {
            (Value::String(a), Value::String(b)) => match (chrono::DateTime::parse_from_rfc3339(a), chrono::DateTime::parse_from_rfc3339(b)) {
                (Ok(a), Ok(b)) => Some(a.cmp(&b)),
                _ => Some(a.cmp(b)),
            },
            (Value::Number(a), Value::Number(b)) => a.as_f64().partial_cmp(&b.as_f64()),
            _ => None,
        }
    };
    operators.iter().all(|(operator, other)| match (operator.as_str(), order(other)) {
        ("$ne", _) => held != other,
        ("$in", _) => other.as_array().is_some_and(|list| list.contains(held)),
        ("$nin", _) => other.as_array().is_some_and(|list| !list.contains(held)),
        ("$gt", Some(order)) => order.is_gt(),
        ("$gte", Some(order)) => order.is_ge(),
        ("$lt", Some(order)) => order.is_lt(),
        ("$lte", Some(order)) => order.is_le(),
        _ => false,
    })
}

/// Whether `doc` is what a filter wants: every field of it, and one of the
/// filters under an `$or`.
fn matches(doc: &Value, filter: &serde_json::Map<String, Value>) -> bool {
    filter.iter().all(|(key, want)| match key.as_str() {
        "$or" => want.as_array().is_some_and(|any| any.iter().filter_map(Value::as_object).any(|one| matches(doc, one))),
        _ => wanted(field(doc, key), want),
    })
}

/// A document's field by its name, or by a path (`metadata.origin`).
fn field<'a>(doc: &'a Value, name: &str) -> Option<&'a Value> {
    name.split('.').try_fold(doc, |within, part| within.get(part))
}

fn absent() -> ResponseTemplate {
    ResponseTemplate::new(404).set_body_json(json!({"ok": false, "error": {"code": "NOT_FOUND", "message": "no such collection or document"}}))
}

impl MemDb {
    /// A server that answers from a database of its own, and a client of it.
    pub(crate) async fn start() -> (MockServer, MemDb, WardsonDbClient) {
        let server = MockServer::start().await;
        let db = MemDb::default();
        Mock::given(wiremock::matchers::any()).respond_with(db.clone()).mount(&server).await;
        let client = WardsonDbClient::from_url(&server.uri());
        (server, db, client)
    }

    /// Puts `doc` into `collection`, which is made when it is not there.
    /// A document without an `_id` is given one.
    pub(crate) fn put(&self, collection: &str, doc: Value) {
        let mut collections = self.collections.lock().unwrap();
        let docs = collections.entry(collection.to_string()).or_default();
        let doc = self.with_id(doc);
        match docs.iter_mut().find(|held| held["_id"] == doc["_id"]) {
            Some(held) => *held = doc,
            None => docs.push(doc),
        }
    }

    fn with_id(&self, mut doc: Value) -> Value {
        if doc.get("_id").and_then(Value::as_str).is_none() {
            let mut written = self.written.lock().unwrap();
            *written += 1;
            doc["_id"] = json!(format!("d{written}"));
        }
        doc
    }

    /// Makes `collection` when it is not there, with nothing in it.
    pub(crate) fn make(&self, collection: &str) {
        self.collections.lock().unwrap().entry(collection.to_string()).or_default();
    }

    /// Removes the documents of `collection` and leaves it there, as the
    /// database does with those whose time is over.
    pub(crate) fn clear(&self, collection: &str) {
        self.collections.lock().unwrap().insert(collection.to_string(), Vec::new());
    }

    /// The documents of `collection`, in the order they were written; none
    /// when there is no such collection.
    pub(crate) fn docs(&self, collection: &str) -> Vec<Value> {
        self.collections.lock().unwrap().get(collection).cloned().unwrap_or_default()
    }

    pub(crate) fn has(&self, collection: &str) -> bool {
        self.collections.lock().unwrap().contains_key(collection)
    }

    /// Whether the database removes what stands in `collection` once its
    /// time is over: it has a retention, and a document of it carries the
    /// field the retention goes by.
    pub(crate) fn is_due(&self, collection: &str) -> bool {
        let Some(field) = self.retentions.lock().unwrap().get(collection).cloned() else { return false };
        self.docs(collection).iter().any(|doc| doc[&field].is_string())
    }

    /// `collection` was never there: its documents and its retention go.
    pub(crate) fn drop_collection(&self, collection: &str) {
        self.collections.lock().unwrap().remove(collection);
        self.retentions.lock().unwrap().remove(collection);
    }

    /// From now on every call that names `collection` is answered 500, or
    /// is answered again.
    pub(crate) fn fail(&self, collection: &str, failing: bool) {
        let mut held = self.failing.lock().unwrap();
        held.retain(|name| name != collection);
        if failing {
            held.push(collection.to_string());
        }
    }

    /// From now on no document is written into `collection`, or is again;
    /// what is asked of it is answered.
    pub(crate) fn fail_writes(&self, collection: &str, failing: bool) {
        let mut held = self.full.lock().unwrap();
        held.retain(|name| name != collection);
        if failing {
            held.push(collection.to_string());
        }
    }

    /// The next `skip` calls that name `collection` are answered, the
    /// `count` after them are answered 500, and those after that again: a
    /// read that fails once, at one place of several. An empty name stands
    /// for every collection together.
    pub(crate) fn fail_calls(&self, collection: &str, skip: u64, count: u64) {
        let mut held = self.failing_some.lock().unwrap();
        held.retain(|(name, _, _)| name != collection);
        held.push((collection.to_string(), skip, count));
    }

    /// How many calls were answered 500 so far.
    pub(crate) fn refused(&self) -> u64 {
        *self.refused.lock().unwrap()
    }
}

impl Respond for MemDb {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let path = request.url.path().trim_matches('/').to_string();
        let parts: Vec<&str> = path.split('/').collect();
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        if let Some(collection) = parts.first()
            && self.failing.lock().unwrap().iter().any(|name| name == collection)
        {
            *self.refused.lock().unwrap() += 1;
            return ResponseTemplate::new(500).set_body_string("the stand-in was told to fail this collection");
        }
        if let Some(collection) = parts.first()
            && let Some((_, skip, count)) = self.failing_some.lock().unwrap().iter_mut().find(|(name, _, count)| (name.is_empty() || name == collection) && *count > 0)
        {
            if *skip > 0 {
                *skip -= 1;
            } else {
                *count -= 1;
                *self.refused.lock().unwrap() += 1;
                return ResponseTemplate::new(500).set_body_string("the stand-in was told to fail this call");
            }
        }
        if matches!((request.method.as_str(), parts.as_slice()), ("POST", [_, "docs"]) | ("PUT" | "PATCH", [_, "docs", _])) && self.full.lock().unwrap().iter().any(|name| name == parts[0]) {
            *self.refused.lock().unwrap() += 1;
            return ResponseTemplate::new(500).set_body_string("the stand-in was told to write nothing into this collection");
        }
        let mut collections = self.collections.lock().unwrap();
        match (request.method.as_str(), parts.as_slice()) {
            ("GET", ["_collections"]) => data(Value::Array(collections.iter().map(|(name, docs)| json!({"name": name, "doc_count": docs.len()})).collect())),
            ("POST", ["_collections"]) => {
                let name = body["name"].as_str().unwrap_or_default().to_string();
                if collections.contains_key(&name) {
                    return ResponseTemplate::new(409).set_body_string("the collection exists");
                }
                collections.insert(name, Vec::new());
                data(json!({}))
            }
            ("GET", [collection]) => match collections.get(*collection) {
                Some(docs) => data(json!({"name": collection, "doc_count": docs.len()})),
                None => absent(),
            },
            ("POST", [collection, "docs"]) => {
                let Some(docs) = collections.get_mut(*collection) else { return absent() };
                let doc = self.with_id(body);
                let id = doc["_id"].clone();
                if docs.iter().any(|held| held["_id"] == id) {
                    return ResponseTemplate::new(409).set_body_string("a document with this _id exists");
                }
                docs.push(doc);
                data(json!({"_id": id}))
            }
            // One whose id is there is passed over, and the rest is written.
            ("POST", [collection, "docs", "_bulk"]) => {
                let Some(docs) = collections.get_mut(*collection) else { return absent() };
                let held = docs.len();
                for doc in body["documents"].as_array().cloned().unwrap_or_default() {
                    let doc = self.with_id(doc);
                    if !docs.iter().any(|held| held["_id"] == doc["_id"]) {
                        docs.push(doc);
                    }
                }
                data(json!({"inserted": docs.len() - held, "errors": []}))
            }
            ("GET", [collection, "docs", id]) => match collections.get(*collection).and_then(|docs| docs.iter().find(|doc| doc["_id"] == *id)) {
                Some(doc) => data(doc.clone()),
                None => absent(),
            },
            ("DELETE", [collection, "docs", id]) => match collections.get_mut(*collection).and_then(|docs| docs.iter().position(|doc| doc["_id"] == *id).map(|at| docs.remove(at))) {
                Some(_) => data(json!({})),
                None => absent(),
            },
            ("PUT", [collection, "docs", id]) => match collections.get_mut(*collection).and_then(|docs| docs.iter_mut().find(|doc| doc["_id"] == *id)) {
                Some(held) => {
                    let mut doc = body;
                    doc["_id"] = json!(id);
                    *held = doc;
                    data(json!({}))
                }
                None => absent(),
            },
            ("PATCH", [collection, "docs", id]) => match collections.get_mut(*collection).and_then(|docs| docs.iter_mut().find(|doc| doc["_id"] == *id)) {
                Some(held) => {
                    for (key, value) in body.as_object().cloned().unwrap_or_default() {
                        held[key] = value;
                    }
                    data(json!({}))
                }
                None => absent(),
            },
            ("PUT", [collection, "ttl"]) if collections.contains_key(*collection) => {
                self.retentions.lock().unwrap().insert(collection.to_string(), body["field"].as_str().unwrap_or_default().to_string());
                data(json!({}))
            }
            ("DELETE", [collection, "ttl"]) => match self.retentions.lock().unwrap().remove(*collection) {
                Some(_) => data(json!({})),
                None => absent(),
            },
            ("DELETE", [collection]) => match collections.remove(*collection) {
                Some(_) => data(json!({})),
                None => absent(),
            },
            ("POST", [collection, "docs", "_delete_by_query"]) => match collections.get_mut(*collection) {
                Some(docs) => {
                    let filter = body["filter"].as_object().cloned().unwrap_or_default();
                    let held = docs.len();
                    docs.retain(|doc| !matches(doc, &filter));
                    data(json!({"deleted": held - docs.len()}))
                }
                None => absent(),
            },
            ("POST", [collection, "distinct"]) => match collections.get(*collection) {
                Some(docs) => {
                    let mut values: Vec<Value> = Vec::new();
                    for value in docs.iter().filter_map(|doc| field(doc, body["field"].as_str().unwrap_or_default())) {
                        if !values.contains(value) {
                            values.push(value.clone());
                        }
                    }
                    let limit = body["limit"].as_u64().unwrap_or(1000) as usize;
                    let truncated = values.len() >= limit;
                    values.truncate(limit);
                    data(json!({"field": body["field"], "count": values.len(), "values": values, "truncated": truncated}))
                }
                None => absent(),
            },
            ("POST", [collection, "query"]) => match collections.get(*collection) {
                Some(docs) => {
                    let filter = body["filter"].as_object().cloned().unwrap_or_default();
                    let found: Vec<Value> = docs.iter().filter(|doc| matches(doc, &filter)).cloned().collect();
                    if body["count_only"] == true { data(json!({"count": found.len()})) } else { data(Value::Array(found)) }
                }
                None => absent(),
            },
            _ => absent(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stand-in answers the client as the database does for what the
    /// tests use of it: a collection is there once it is made, a document
    /// is read back by the id it was given, replaced and patched in place,
    /// found by a filter on its fields, and an absent collection is an
    /// absence to `collection_exists` and an error to a query.
    #[tokio::test]
    async fn the_stand_in_keeps_documents_as_the_clients_calls_expect() {
        let (_server, mem, db) = MemDb::start().await;
        assert!(!db.collection_exists("sessions.main.meta").await.unwrap());
        assert!(db.query("sessions.main.meta", &json!({"limit": 10})).await.is_err());
        db.create_collection("sessions.main.meta").await.unwrap();
        assert!(db.collection_exists("sessions.main.meta").await.unwrap());
        assert_eq!(db.list_collections().await.unwrap(), ["sessions.main.meta"]);

        let id = db.write("sessions.main.meta", &json!({"name": "main", "state": "Active"})).await.unwrap();
        assert_eq!(db.read("sessions.main.meta", &id).await.unwrap()["name"], "main");
        db.update("sessions.main.meta", &id, &json!({"name": "main", "state": "Detached"})).await.unwrap();
        assert_eq!(mem.docs("sessions.main.meta"), [json!({"_id": id, "name": "main", "state": "Detached"})]);
        db.patch_document("sessions.main.meta", &id, &json!({"state": "Closed"})).await.unwrap();
        assert_eq!(db.query("sessions.main.meta", &json!({"limit": 10, "filter": {"state": "Closed"}})).await.unwrap().len(), 1);
        assert!(db.query("sessions.main.meta", &json!({"limit": 10, "filter": {"state": "Active"}})).await.unwrap().is_empty());

        mem.put("config.system", json!({"_id": "config", "name": "Embra"}));
        assert!(mem.has("config.system"));
        mem.make("tools.turn_trace");
        mem.make("config.system");
        assert!(db.query("tools.turn_trace", &json!({"limit": 10})).await.unwrap().is_empty() && mem.docs("config.system").len() == 1);
        assert_eq!(db.read("config.system", "config").await.unwrap()["name"], "Embra");
        assert!(db.read("config.system", "other").await.is_err());
        mem.put("config.system", json!({"_id": "other"}));
        db.delete("config.system", "other").await.unwrap();
        assert!(crate::db::error::is_not_found(&db.delete("config.system", "other").await.unwrap_err()));
        assert_eq!(mem.docs("config.system").len(), 1);
        let taken = db.write("config.system", &json!({"_id": "config", "name": "Other"})).await.unwrap_err();
        assert!(taken.downcast_ref::<crate::db::WardsonDbError>().is_some_and(|error| error.is_conflict()), "{taken}");

        // A filter on a time compares the times, whatever digits each was written with.
        mem.put("reminders", json!({"message": "tea", "fired_at": "2026-12-10T20:00:00.5+00:00"}));
        mem.put("reminders", json!({"message": "walk", "fired_at": "2026-12-10T20:00:00.123456+00:00"}));
        for (since, fired) in [("2026-12-10T20:00:00.2+00:00", 1), ("2026-12-10T20:00:00+00:00", 2), ("2026-12-10T21:00:00+00:00", 0)] {
            assert_eq!(db.query("reminders", &json!({"limit": 10, "filter": {"fired_at": {"$gt": since}}})).await.unwrap().len(), fired, "{since}");
        }
        assert_eq!(db.query("reminders", &json!({"limit": 10, "filter": {"message": {"$ne": "tea"}}})).await.unwrap().len(), 1);
        assert_eq!(db.query("reminders", &json!({"limit": 10, "filter": {"message": {"$in": ["walk", "swim"]}}})).await.unwrap().len(), 1);

        // The values of a field, each once, and whether it ended at the limit.
        mem.put("reminders", json!({"message": "walk", "fired_at": "2026-12-10T22:00:00+00:00"}));
        assert_eq!(db.distinct("reminders", "message", 10).await.unwrap(), (vec![json!("tea"), json!("walk")], false));
        assert_eq!(db.distinct("reminders", "message", 1).await.unwrap(), (vec![json!("tea")], true));
        assert!(crate::db::error::is_not_found(&db.distinct("nowhere", "message", 10).await.unwrap_err()));

        // What has a retention goes once it carries the field it goes by.
        assert!(crate::db::error::is_not_found(&db.set_ttl("nowhere", 7, "deleted_at").await.unwrap_err()));
        db.set_ttl("reminders", 7, "deleted_at").await.unwrap();
        assert!(!mem.is_due("reminders"));
        mem.put("reminders", json!({"message": "tea", "deleted_at": "2026-12-10T20:00:00Z"}));
        assert!(mem.is_due("reminders"));
        db.delete_ttl("reminders").await.unwrap();
        assert!(!mem.is_due("reminders"));
        db.delete_ttl("reminders").await.expect("there is none any more, which is no failure");

        mem.fail("sessions.main.meta", true);
        assert!(db.collection_exists("sessions.main.meta").await.is_err(), "a failing server is no absence");
        assert_eq!(mem.refused(), 1);
        mem.fail("sessions.main.meta", false);
        assert!(db.collection_exists("sessions.main.meta").await.unwrap());
        assert_eq!(mem.refused(), 1);
    }
}
