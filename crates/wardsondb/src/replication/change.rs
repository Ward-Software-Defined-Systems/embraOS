//! A change: one write of one replica to one replicated collection.
//!
//! A replica's changes to a collection are a **stream**: numbered from 1
//! (`oseq`), each naming the hash of the one before it (`prev`), each signed
//! by the stream's key. The key's public half names the stream (`origin`);
//! its secret half never leaves the replica that writes it. A replica that
//! holds a change can verify it without asking anyone, pass it on to a
//! third replica unchanged, and prove what the origin wrote: two changes of
//! one stream under one number are that origin's two histories.
//!
//! The hash covers a canonical encoding this module writes itself, field by
//! field with lengths in front, and the document as JSON with its keys in
//! byte order and no space. It does not rest on how a JSON library happens
//! to order a map.

use aws_lc_rs::digest;
use aws_lc_rs::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The length of a stream's name (an Ed25519 public key) and of a hash.
pub const KEY_LEN: usize = 32;
/// The length of a signature.
pub const SIG_LEN: usize = 64;
/// What the hash begins with: the encoding's name and version.
const DOMAIN: &[u8] = b"wardsondb.change.v1\0";

/// A stream's name: the public key its changes verify under.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Origin(pub [u8; KEY_LEN]);

/// The length of a journal's id.
pub const JOURNAL_ID_LEN: usize = 16;

/// A journal's id: random, made when a collection is enabled and again
/// when its replica is given a new stream. A reader keeps it with the
/// place it read a journal to, and reads from the start when it meets
/// another one: a database that was brought back from a copy holds
/// another journal under the same places.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct JournalId(pub [u8; JOURNAL_ID_LEN]);

impl JournalId {
    /// The id of a journal a reader was not told the id of.
    pub const NONE: JournalId = JournalId([0; JOURNAL_ID_LEN]);

    pub fn random() -> Result<JournalId, String> {
        let mut id = [0u8; JOURNAL_ID_LEN];
        aws_lc_rs::rand::fill(&mut id)
            .map_err(|_| "the system gave no random bytes".to_string())?;
        Ok(JournalId(id))
    }
}

impl Default for JournalId {
    fn default() -> Self {
        JournalId::NONE
    }
}

/// A change's hash.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Hash(pub [u8; KEY_LEN]);

impl Hash {
    /// What the first change of a stream names as the one before it.
    pub const NONE: Hash = Hash([0; KEY_LEN]);
}

/// The version of a document: the change that last wrote it, or deleted it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct Version {
    pub origin: Origin,
    pub oseq: u64,
}

/// What a change does to its document.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    /// The document is `doc` from here on.
    Put,
    /// The document is gone; its id keeps the change as its version.
    Delete,
}

/// One change, as it is journaled, served and applied.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub origin: Origin,
    pub oseq: u64,
    /// The hash of the origin's change before this one; [`Hash::NONE`] for
    /// its first.
    pub prev: Hash,
    pub op: Op,
    /// The document's id.
    pub id: String,
    /// The version of the document the origin wrote this over: `None` for an
    /// id that was never there.
    pub base: Option<Version>,
    /// The document after a put, as every replica stores it; absent for a
    /// delete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<Value>,
    pub hash: Hash,
    pub sig: Signature,
}

/// A signature over a change's hash.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Signature(pub [u8; SIG_LEN]);

/// What a change of a stream is to say, before it is hashed and signed.
pub struct Draft {
    pub oseq: u64,
    pub prev: Hash,
    pub op: Op,
    pub id: String,
    pub base: Option<Version>,
    pub doc: Option<Value>,
}

/// What a change says: everything its hash covers but the collection.
struct Said<'a> {
    origin: &'a Origin,
    oseq: u64,
    prev: &'a Hash,
    op: Op,
    id: &'a str,
    base: Option<&'a Version>,
    doc: Option<&'a Value>,
}

impl Said<'_> {
    /// The hash of a change that says this, in `collection`.
    fn hash(&self, collection: &str) -> Hash {
        let mut ctx = digest::Context::new(&digest::SHA256);
        ctx.update(DOMAIN);
        ctx.update(&(collection.len() as u32).to_be_bytes());
        ctx.update(collection.as_bytes());
        ctx.update(&self.origin.0);
        ctx.update(&self.oseq.to_be_bytes());
        ctx.update(&self.prev.0);
        ctx.update(&[match self.op {
            Op::Put => 1,
            Op::Delete => 2,
        }]);
        ctx.update(&(self.id.len() as u32).to_be_bytes());
        ctx.update(self.id.as_bytes());
        match self.base {
            None => ctx.update(&[0]),
            Some(version) => {
                ctx.update(&[1]);
                ctx.update(&version.origin.0);
                ctx.update(&version.oseq.to_be_bytes());
            }
        }
        match self.doc {
            None => ctx.update(&[0]),
            Some(doc) => {
                let mut canonical = Vec::new();
                write_canonical(doc, &mut canonical);
                ctx.update(&[1]);
                ctx.update(&(canonical.len() as u64).to_be_bytes());
                ctx.update(&canonical);
            }
        }
        let mut hash = [0u8; KEY_LEN];
        hash.copy_from_slice(ctx.finish().as_ref());
        Hash(hash)
    }
}

/// Why a change is not one.
#[derive(Debug, PartialEq, Eq)]
pub enum ChangeFault {
    /// A put without a document, a delete with one, a first change that
    /// names one before it, a number 0.
    Shape(&'static str),
    /// The hash is not the hash of what the change says.
    Hash,
    /// The signature is not the origin's over the hash.
    Signature,
}

impl std::fmt::Display for ChangeFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChangeFault::Shape(what) => write!(f, "the change is malformed: {what}"),
            ChangeFault::Hash => f.write_str("the change's hash is not the hash of what it says"),
            ChangeFault::Signature => {
                f.write_str("the change's signature is not its origin's over its hash")
            }
        }
    }
}

impl Change {
    /// The version this change gives its document.
    pub fn version(&self) -> Version {
        Version {
            origin: self.origin,
            oseq: self.oseq,
        }
    }

    /// What this change says, as its hash covers it.
    fn said(&self) -> Said<'_> {
        Said {
            origin: &self.origin,
            oseq: self.oseq,
            prev: &self.prev,
            op: self.op,
            id: &self.id,
            base: self.base.as_ref(),
            doc: self.doc.as_ref(),
        }
    }

    /// A change of `key`'s stream that says `draft`, hashed and signed.
    pub fn signed(collection: &str, key: &StreamKey, draft: Draft) -> Change {
        let origin = key.origin();
        let hash = Said {
            origin: &origin,
            oseq: draft.oseq,
            prev: &draft.prev,
            op: draft.op,
            id: &draft.id,
            base: draft.base.as_ref(),
            doc: draft.doc.as_ref(),
        }
        .hash(collection);
        let sig = key.sign(&hash);
        Change {
            origin,
            oseq: draft.oseq,
            prev: draft.prev,
            op: draft.op,
            id: draft.id,
            base: draft.base,
            doc: draft.doc,
            hash,
            sig,
        }
    }

    /// Whether this is a change of `collection` its origin signed: its
    /// shape, its hash, its signature. Nothing here looks at another change.
    pub fn verify(&self, collection: &str) -> Result<(), ChangeFault> {
        if self.oseq == 0 {
            return Err(ChangeFault::Shape("its number is 0"));
        }
        if (self.oseq == 1) != (self.prev == Hash::NONE) {
            return Err(ChangeFault::Shape(
                "only a stream's first change names none before it",
            ));
        }
        match (self.op, &self.doc) {
            (Op::Put, None) => return Err(ChangeFault::Shape("a put without a document")),
            (Op::Delete, Some(_)) => return Err(ChangeFault::Shape("a delete with a document")),
            _ => {}
        }
        if self.said().hash(collection) != self.hash {
            return Err(ChangeFault::Hash);
        }
        UnparsedPublicKey::new(&ED25519, self.origin.0)
            .verify(&self.hash.0, &self.sig.0)
            .map_err(|_| ChangeFault::Signature)
    }
}

/// A stream's key pair: the replica's own, for one collection.
pub struct StreamKey {
    pair: Ed25519KeyPair,
    pkcs8: Vec<u8>,
}

impl StreamKey {
    /// A new key from the system's random source.
    pub fn generate() -> Result<StreamKey, String> {
        let pair = Ed25519KeyPair::generate()
            .map_err(|_| "the system gave no key for the stream".to_string())?;
        let pkcs8 = pair
            .to_pkcs8()
            .map_err(|_| "the stream's key does not encode".to_string())?
            .as_ref()
            .to_vec();
        Ok(StreamKey { pair, pkcs8 })
    }

    /// The key as it is stored (PKCS#8).
    pub fn to_stored(&self) -> &[u8] {
        &self.pkcs8
    }

    /// A stored key.
    pub fn from_stored(pkcs8: &[u8]) -> Result<StreamKey, String> {
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8)
            .map_err(|e| format!("the stored stream key does not read: {e}"))?;
        Ok(StreamKey {
            pair,
            pkcs8: pkcs8.to_vec(),
        })
    }

    pub fn origin(&self) -> Origin {
        let mut origin = [0u8; KEY_LEN];
        origin.copy_from_slice(self.pair.public_key().as_ref());
        Origin(origin)
    }

    fn sign(&self, hash: &Hash) -> Signature {
        let mut sig = [0u8; SIG_LEN];
        sig.copy_from_slice(self.pair.sign(&hash.0).as_ref());
        Signature(sig)
    }
}

/// `value` as canonical JSON: an object's keys in the byte order of their
/// UTF-8, no space, strings and numbers as `serde_json` writes them. The
/// order is made here: it holds whether or not the JSON library keeps a
/// map in insertion order.
pub fn write_canonical(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
            out.push(b'{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_scalar(&Value::String(key.clone()), out);
                out.push(b':');
                write_canonical(&map[key], out);
            }
            out.push(b'}');
        }
        Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_canonical(item, out);
            }
            out.push(b']');
        }
        scalar => write_scalar(scalar, out),
    }
}

/// A string, a number, a boolean or null, as `serde_json` writes it.
fn write_scalar(value: &Value, out: &mut Vec<u8>) {
    // Writing a scalar to a `Vec` cannot fail.
    let _ = serde_json::to_writer(&mut *out, value);
}

// ─── Hex in JSON ───────────────────────────────────────────────────

fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 15) as usize] as char);
    }
    out
}

fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let text = text.as_bytes();
    if text.len() != N * 2 {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; N];
    for (i, pair) in text.as_chunks::<2>().0.iter().enumerate() {
        out[i] = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(out)
}

impl Origin {
    /// The stream's name as a document carries it (`_origin`).
    pub fn to_hex(self) -> String {
        to_hex(&self.0)
    }

    pub fn from_hex(text: &str) -> Option<Origin> {
        from_hex::<KEY_LEN>(text).map(Origin)
    }
}

macro_rules! hex_in_json {
    ($name:ident, $len:expr, $what:expr) => {
        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}({})", stringify!($name), to_hex(&self.0))
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&to_hex(&self.0))
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                from_hex::<$len>(&text).map($name).ok_or_else(|| {
                    serde::de::Error::custom(concat!($what, " is lowercase hex of its length"))
                })
            }
        }
    };
}

hex_in_json!(Origin, KEY_LEN, "a stream's name");
hex_in_json!(JournalId, JOURNAL_ID_LEN, "a journal's id");
hex_in_json!(Hash, KEY_LEN, "a hash");
hex_in_json!(Signature, SIG_LEN, "a signature");

#[cfg(test)]
mod tests {
    use super::*;

    /// A change is verified by the hash of what its reader parsed: every
    /// number has to be read back as the one that was printed. Without the
    /// JSON library's exact reading some of the smallest and the largest
    /// come back as their neighbour, and a change with one verified nowhere
    /// but at its origin.
    #[test]
    fn a_change_with_any_number_verifies_after_it_was_read_back() {
        let key = StreamKey::generate().unwrap();
        let mut numbers = vec![
            1.2e-21,
            f64::MIN_POSITIVE,
            f64::MAX,
            5e-324,
            0.1,
            1e23,
            -0.0,
        ];
        // Doubles of every size, by their bits.
        let mut bits = 0x9e37_79b9_7f4a_7c15u64;
        while numbers.len() < 20_000 {
            bits = bits
                .wrapping_mul(0x5851_f42d_4c95_7f2d)
                .wrapping_add(0x1405_7b7e_f767_814f);
            let number = f64::from_bits(bits ^ (bits >> 31));
            if number.is_finite() {
                numbers.push(number);
            }
        }
        for number in &numbers {
            let text = serde_json::to_string(number).unwrap();
            let back: f64 = serde_json::from_str(&text).unwrap();
            assert_eq!(back.to_bits(), number.to_bits(), "{text}");
        }
        let draft = Draft {
            oseq: 1,
            prev: Hash::NONE,
            op: Op::Put,
            id: "a".into(),
            base: None,
            doc: Some(serde_json::json!({ "numbers": numbers })),
        };
        let change = Change::signed("ledger", &key, draft);
        let read: Change = serde_json::from_slice(&serde_json::to_vec(&change).unwrap()).unwrap();
        assert_eq!(read.verify("ledger"), Ok(()));
    }
    use serde_json::json;

    fn put(key: &StreamKey, oseq: u64, prev: Hash, id: &str, doc: Value) -> Change {
        let draft = Draft {
            oseq,
            prev,
            op: Op::Put,
            id: id.to_string(),
            base: None,
            doc: Some(doc),
        };
        Change::signed("ledger", key, draft)
    }

    fn delete(key: &StreamKey, oseq: u64, of: &Change) -> Change {
        let draft = Draft {
            oseq,
            prev: of.hash,
            op: Op::Delete,
            id: of.id.clone(),
            base: Some(of.version()),
            doc: None,
        };
        Change::signed("ledger", key, draft)
    }

    /// The canonical form has an object's keys in byte order at every
    /// depth and no space, whatever order they were given in.
    #[test]
    fn the_canonical_form_orders_keys_itself() {
        let mut out = Vec::new();
        let doc: Value = serde_json::from_str(
            r#"{"b": [3, {"z": null, "a": true}], "a": {"y": 1.5, "x": "é\n\"q\""}, "B": -7, "": 0}"#,
        )
        .unwrap();
        write_canonical(&doc, &mut out);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            r#"{"":0,"B":-7,"a":{"x":"é\n\"q\"","y":1.5},"b":[3,{"a":true,"z":null}]}"#
        );
        // The same document with its keys given in another order.
        let again: Value = serde_json::from_str(
            r#"{"": 0, "a": {"x": "é\n\"q\"", "y": 1.5}, "B": -7, "b": [3, {"a": true, "z": null}]}"#,
        )
        .unwrap();
        let (mut one, mut two) = (Vec::new(), Vec::new());
        write_canonical(&doc, &mut one);
        write_canonical(&again, &mut two);
        assert_eq!(one, two);
        // An array's order is its own.
        let (mut ab, mut ba) = (Vec::new(), Vec::new());
        write_canonical(&json!([1, 2]), &mut ab);
        write_canonical(&json!([2, 1]), &mut ba);
        assert_ne!(ab, ba);
    }

    /// A change verifies as its origin wrote it, in its collection, and in
    /// no other form: every field is under the hash, and the hash under the
    /// signature.
    #[test]
    fn a_change_verifies_as_its_origin_wrote_it_and_in_no_other_form() {
        let key = StreamKey::generate().unwrap();
        let first = put(&key, 1, Hash::NONE, "a", json!({"_id": "a", "n": 1}));
        assert_eq!(first.verify("ledger"), Ok(()));
        assert_eq!(first.origin, key.origin());
        let second = delete(&key, 2, &first);
        assert_eq!(second.verify("ledger"), Ok(()));

        // Another collection, and each field changed alone.
        assert_eq!(first.verify("other"), Err(ChangeFault::Hash));
        let other = StreamKey::generate().unwrap();
        let altered: Vec<Change> = vec![
            Change {
                origin: other.origin(),
                ..first.clone()
            },
            Change {
                oseq: 2,
                prev: first.hash,
                ..first.clone()
            },
            Change {
                id: "b".into(),
                ..first.clone()
            },
            Change {
                base: Some(second.version()),
                ..first.clone()
            },
            Change {
                doc: Some(json!({"_id": "a", "n": 2})),
                ..first.clone()
            },
            Change {
                prev: Hash([7; KEY_LEN]),
                ..second.clone()
            },
            Change {
                base: None,
                ..second.clone()
            },
            // Written over another version: another number, another stream.
            Change {
                base: Some(Version {
                    oseq: 9,
                    ..first.version()
                }),
                ..second.clone()
            },
            Change {
                base: Some(Version {
                    origin: other.origin(),
                    ..first.version()
                }),
                ..second.clone()
            },
        ];
        for change in altered {
            assert_eq!(
                change.verify("ledger"),
                Err(ChangeFault::Hash),
                "{change:?}"
            );
        }
        // A hash that is right under a signature that is another key's.
        let forged = put(&other, 1, Hash::NONE, "a", json!({"_id": "a", "n": 1}));
        let stolen = Change {
            origin: key.origin(),
            ..forged.clone()
        };
        assert_eq!(stolen.verify("ledger"), Err(ChangeFault::Hash));
        let resigned = Change {
            sig: forged.sig,
            ..first.clone()
        };
        assert_eq!(resigned.verify("ledger"), Err(ChangeFault::Signature));
        // The shapes that are no change.
        let shapes = [
            Change {
                oseq: 0,
                ..first.clone()
            },
            Change {
                prev: Hash([1; KEY_LEN]),
                ..first.clone()
            },
            Change {
                prev: Hash::NONE,
                ..second.clone()
            },
            Change {
                doc: None,
                ..first.clone()
            },
            Change {
                doc: Some(json!({})),
                ..second.clone()
            },
        ];
        for change in shapes {
            assert!(
                matches!(change.verify("ledger"), Err(ChangeFault::Shape(_))),
                "{change:?}"
            );
        }
    }

    /// The hash does not rest on the order a document's keys are held in.
    #[test]
    fn the_hash_is_of_the_document_whatever_order_its_keys_are_in() {
        let key = StreamKey::generate().unwrap();
        let one: Value =
            serde_json::from_str(r#"{"_id": "a", "b": 1, "a": {"d": 1, "c": 2}}"#).unwrap();
        let two: Value =
            serde_json::from_str(r#"{"a": {"c": 2, "d": 1}, "b": 1, "_id": "a"}"#).unwrap();
        assert_eq!(
            put(&key, 1, Hash::NONE, "a", one).hash,
            put(&key, 1, Hash::NONE, "a", two).hash
        );
    }

    /// A change is JSON on the wire and in the journal, and reads back as
    /// itself; a stored key signs as it did before it was stored.
    #[test]
    fn a_change_and_a_key_read_back_as_themselves() {
        let key = StreamKey::generate().unwrap();
        let first = put(&key, 1, Hash::NONE, "a", json!({"_id": "a", "n": 1}));
        let deleted = delete(&key, 2, &first);
        for change in [&first, &deleted] {
            let text = serde_json::to_string(change).unwrap();
            let read: Change = serde_json::from_str(&text).unwrap();
            assert_eq!(&read, change);
            assert_eq!(read.verify("ledger"), Ok(()));
        }
        let text = serde_json::to_value(&deleted).unwrap();
        assert_eq!(text["op"], "delete");
        assert_eq!(text["origin"].as_str().unwrap().len(), 64);
        assert_eq!(text["sig"].as_str().unwrap().len(), 128);
        assert!(text.get("doc").is_none());
        assert_eq!(text["base"]["oseq"], 1);
        // Hex of another length or case, and a field the type does not have.
        assert!(serde_json::from_value::<Origin>(json!("ab")).is_err());
        assert!(serde_json::from_value::<Hash>(json!("AB".repeat(32))).is_err());
        let mut more = serde_json::to_value(&first).unwrap();
        more["extra"] = json!(1);
        assert!(serde_json::from_value::<Change>(more).is_err());

        let again = StreamKey::from_stored(key.to_stored()).unwrap();
        assert_eq!(again.origin(), key.origin());
        let third = put(&again, 1, Hash::NONE, "a", json!({"_id": "a", "n": 1}));
        assert_eq!(third, first, "Ed25519 signs one message one way");
        assert!(StreamKey::from_stored(b"not a key").is_err());
    }
}
