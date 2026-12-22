//! The RFID cards, shared by every box on one library.
//!
//! Each box keeps its own card table. So that a card taught on one plays the
//! same on the others, the library keeps one shared table in
//! `status/rfid-cards.json`, and Studio reconciles every box it reaches.
//!
//! Next to the table it remembers, per MAC, what that box had when last seen.
//! That tells a change made *at the box* from a box that is merely behind:
//!
//! * differs from `seen`: changed at the box, so it wins and is learnt;
//! * equals `seen` but not the table: stale, so the shared value is pushed;
//! * a box never seen adds what the table lacks; on a conflict the table wins.
//!
//! Unassigning leaves a tombstone, for a box that was off. A card *missing* on
//! a box is pushed again and never read as a deletion: a box whose memory was
//! wiped must get its cards back, not wipe the others.
//!
//! Only what differs is pushed, because storing a card also resets its saved
//! play position. The logic here does no device calls; `studio` does.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::Result;
use serde_json::{json, Map, Value};

use crate::files::{join_remote, relative_remote};
use crate::paths;
use crate::state_file::{self, LoadStatus, StateFile};

/// The firmware stores modification cards (sleep timer, lock, …) as modes from
/// here on.
pub const MOD_ID_MIN: i64 = 100;

/// What a card does, independent of any one box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Card {
    /// A file or folder of the library.
    Path { path: String, play_mode: i64 },
    /// Anything else, passed on verbatim: web radio, a path outside the root.
    Verbatim { file_or_url: String, play_mode: i64 },
    /// A modification card.
    Mod { id: i64 },
}

fn integer(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|f| f as i64))
        .or_else(|| value.as_str()?.trim().parse().ok())
}

impl Card {
    /// From a box's `/rfid` entry; None if unusable.
    pub fn from_device(raw: &Value, remote_root: &str) -> Option<Self> {
        if !raw["modId"].is_null() {
            return integer(&raw["modId"]).filter(|id| *id > 0).map(|id| Card::Mod { id });
        }
        let play_mode = integer(&raw["playMode"]).filter(|m| *m > 0)?;
        let target = raw["fileOrUrl"].as_str().filter(|t| !t.is_empty())?;
        let path = if target.contains("://") { None } else { relative_remote(target, remote_root) };
        Some(match path {
            Some(path) => Card::Path { path, play_mode },
            None => Card::Verbatim { file_or_url: target.into(), play_mode },
        })
    }

    /// The fields a box wants, without the card's id.
    pub fn to_device(&self, remote_root: &str) -> Value {
        match self {
            Card::Path { path, play_mode } => {
                json!({"fileOrUrl": join_remote(remote_root, [path]), "playMode": play_mode})
            }
            Card::Verbatim { file_or_url, play_mode } => {
                json!({"fileOrUrl": file_or_url, "playMode": play_mode})
            }
            Card::Mod { id } => json!({"modId": id}),
        }
    }

    pub fn path(&self) -> Option<&str> {
        match self {
            Card::Path { path, .. } => Some(path),
            _ => None,
        }
    }

    fn from_json(value: &Value) -> Option<Self> {
        if let Some(id) = value["modId"].as_i64() {
            return Some(Card::Mod { id });
        }
        let play_mode = value["playMode"].as_i64()?;
        if let Some(path) = value["path"].as_str() {
            return Some(Card::Path { path: path.into(), play_mode });
        }
        Some(Card::Verbatim { file_or_url: value["fileOrUrl"].as_str()?.into(), play_mode })
    }

    fn to_json(&self) -> Value {
        match self {
            Card::Path { path, play_mode } => json!({"path": path, "playMode": play_mode}),
            Card::Verbatim { file_or_url, play_mode } => {
                json!({"fileOrUrl": file_or_url, "playMode": play_mode})
            }
            Card::Mod { id } => json!({"modId": id}),
        }
    }
}

pub type Table = BTreeMap<String, Card>;

fn table_from(value: Option<&Value>) -> Table {
    let entries = value.and_then(Value::as_object).into_iter().flatten();
    entries.filter_map(|(tag, card)| Some((tag.clone(), Card::from_json(card)?))).collect()
}

fn table_json(table: &Table) -> Value {
    Value::Object(table.iter().map(|(tag, card)| (tag.clone(), card.to_json())).collect())
}

/// What reconciling one box needs.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub push: Vec<(String, Card)>,
    pub delete: Vec<String>,
    /// Cards taken over from the box.
    pub learned: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct CardRegistry {
    file: StateFile,
    pub cards: Table,
    /// Tag -> when it was unassigned.
    deleted: BTreeMap<String, f64>,
    /// MAC -> that box's table when last seen.
    seen: BTreeMap<String, Table>,
    /// MAC -> the address last used for it.
    hosts: BTreeMap<String, String>,
    pub load_status: LoadStatus,
}

impl CardRegistry {
    pub fn load() -> Self {
        Self::load_from(paths::status_dir().join("rfid-cards.json"))
    }

    pub fn load_from(path: PathBuf) -> Self {
        let (data, load_status) = state_file::read(&path);
        let empty = Map::new();
        let object = |key: &str| data.get(key).and_then(Value::as_object).unwrap_or(&empty);
        CardRegistry {
            file: StateFile::new(path),
            cards: table_from(data.get("cards")),
            deleted: object("deleted").iter().filter_map(|(t, at)| Some((t.clone(), at.as_f64()?))).collect(),
            seen: object("seen").iter().map(|(mac, table)| (mac.clone(), table_from(Some(table)))).collect(),
            hosts: object("hosts")
                .iter()
                .filter_map(|(m, h)| Some((m.clone(), h.as_str()?.into())))
                .collect(),
            load_status,
        }
    }

    pub fn save(&mut self) -> Result<()> {
        let seen: Map<String, Value> =
            self.seen.iter().map(|(mac, t)| (mac.clone(), table_json(t))).collect();
        let payload = json!({
            "cards": table_json(&self.cards),
            "deleted": self.deleted,
            "hosts": self.hosts,
            "seen": seen,
        });
        self.file.save(&state_file::to_json(&state_file::sorted(payload), " ")?)
    }

    /// Would saving this one write the same as that one?
    pub fn same_as(&self, other: &Self) -> bool {
        self.cards == other.cards
            && self.deleted == other.deleted
            && self.seen == other.seen
            && self.hosts == other.hosts
    }

    /// Has any box been read, or any card assigned? Until then the UI says
    /// "unknown" rather than "no card".
    pub fn known(&self) -> bool {
        !(self.cards.is_empty() && self.seen.is_empty() && self.deleted.is_empty())
    }

    pub fn assign(&mut self, tag: &str, card: Card) {
        self.cards.insert(tag.into(), card);
        self.deleted.remove(tag);
    }

    pub fn unassign(&mut self, tag: &str) {
        self.cards.remove(tag);
        self.deleted.insert(tag.into(), state_file::unix_time());
    }

    /// The key a box's `seen` table is under: its MAC or, before this run has
    /// read the box, the MAC last seen at its address.
    pub fn key_for(&self, mac: &str, host: &str) -> Option<String> {
        if !mac.is_empty() {
            return Some(mac.into());
        }
        self.hosts.iter().find(|(_, h)| *h == host).map(|(mac, _)| mac.clone())
    }

    /// What a box was last known to have for this card.
    pub fn seen_card(&self, mac: &str, tag: &str) -> Option<&Card> {
        self.seen.get(mac)?.get(tag)
    }

    /// Merge a box's table into the shared one and say what the box needs.
    /// Changes the table and `seen`; save afterwards.
    pub fn plan(&mut self, mac: &str, device: Table, host: &str) -> Plan {
        self.hosts.retain(|_, h| h != host);
        self.hosts.insert(mac.into(), host.into());

        let last = self.seen.get(mac);
        let mut learned = Vec::new();
        for (tag, card) in &device {
            if self.cards.get(tag) == Some(card) {
                continue;
            }
            let changed_at_box = last.is_some_and(|last| last.get(tag) != Some(card));
            let unknown = !self.cards.contains_key(tag) && !self.deleted.contains_key(tag);
            if changed_at_box || unknown {
                self.cards.insert(tag.clone(), card.clone());
                self.deleted.remove(tag);
                learned.push(tag.clone());
            }
        }
        let plan = Plan {
            push: self
                .cards
                .iter()
                .filter(|(tag, card)| device.get(*tag) != Some(*card))
                .map(|(tag, card)| (tag.clone(), card.clone()))
                .collect(),
            delete: device.keys().filter(|tag| self.is_tombstoned(tag)).cloned().collect(),
            learned,
        };
        self.seen.insert(mac.into(), device);
        plan
    }

    fn is_tombstoned(&self, tag: &str) -> bool {
        !self.cards.contains_key(tag) && self.deleted.contains_key(tag)
    }

    /// Note that a box now has this card (or, with None, no longer has it).
    pub fn confirm(&mut self, mac: &str, tag: &str, card: Option<&Card>) {
        let seen = self.seen.entry(mac.into()).or_default();
        match card {
            Some(card) => seen.insert(tag.into(), card.clone()),
            None => seen.remove(tag),
        };
    }

    /// Cards a box does not have the way the table says; all of them for a box
    /// never read, since we cannot know.
    pub fn pending(&self, key: Option<&str>) -> BTreeSet<String> {
        let Some(last) = key.and_then(|k| self.seen.get(k)) else {
            return self.cards.keys().cloned().collect();
        };
        let missing =
            self.cards.iter().filter(|(tag, card)| last.get(*tag) != Some(*card)).map(|(tag, _)| tag);
        missing.chain(last.keys().filter(|tag| self.is_tombstoned(tag))).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> CardRegistry {
        CardRegistry::load_from(PathBuf::from("/nonexistent/rfid-cards.json"))
    }

    fn song(path: &str) -> Card {
        Card::Path { path: path.into(), play_mode: 1 }
    }

    fn table(cards: &[(&str, Card)]) -> Table {
        cards.iter().map(|(t, c)| (t.to_string(), c.clone())).collect()
    }

    #[test]
    fn a_new_box_adds_cards_but_loses_conflicts() {
        let mut reg = registry();
        reg.assign("1", song("a"));
        let plan = reg.plan("M1", table(&[("1", song("b")), ("2", song("c"))]), "h1");
        assert_eq!(plan.learned, ["2"]);
        assert_eq!(plan.push, [("1".to_string(), song("a"))]);
        assert_eq!(reg.cards, table(&[("1", song("a")), ("2", song("c"))]));
    }

    #[test]
    fn a_change_at_a_known_box_wins_and_a_stale_box_gets_the_table() {
        let mut reg = registry();
        reg.plan("M1", table(&[("1", song("a"))]), "h1");
        reg.plan("M2", table(&[("1", song("a"))]), "h2");
        assert_eq!(reg.plan("M1", table(&[("1", song("new"))]), "h1").learned, ["1"]);
        let plan = reg.plan("M2", table(&[("1", song("a"))]), "h2");
        assert!(plan.learned.is_empty());
        assert_eq!(plan.push, [("1".to_string(), song("new"))]);
    }

    #[test]
    fn a_wiped_box_gets_its_cards_back() {
        let mut reg = registry();
        reg.plan("M1", table(&[("1", song("a"))]), "h1");
        let plan = reg.plan("M1", Table::new(), "h1");
        assert_eq!(plan.push.len(), 1);
        assert_eq!(reg.cards.len(), 1);
    }

    #[test]
    fn unassigning_reaches_a_box_that_was_off() {
        let mut reg = registry();
        reg.plan("M1", table(&[("1", song("a"))]), "h1");
        reg.unassign("1");
        assert_eq!(reg.pending(Some("M1")).len(), 1);
        let plan = reg.plan("M1", table(&[("1", song("a"))]), "h1");
        assert_eq!((plan.delete.as_slice(), plan.push.len()), (["1".to_string()].as_slice(), 0));
        reg.confirm("M1", "1", None);
        assert!(reg.pending(Some("M1")).is_empty());
    }

    #[test]
    fn device_entries_map_to_the_library_and_back() {
        let raw = json!({"id": "1", "fileOrUrl": "/mp3/Lieder/a.mp3", "playMode": 1});
        let card = Card::from_device(&raw, "/mp3").unwrap();
        assert_eq!(card, song("Lieder/a.mp3"));
        assert_eq!(card.to_device("/other")["fileOrUrl"], "/other/Lieder/a.mp3");
        let radio = json!({"fileOrUrl": "http://radio/x", "playMode": 8});
        assert!(matches!(Card::from_device(&radio, "/"), Some(Card::Verbatim { .. })));
        assert_eq!(Card::from_device(&json!({"modId": "110"}), "/"), Some(Card::Mod { id: 110 }));
        assert_eq!(Card::from_device(&json!({"fileOrUrl": "/x", "playMode": 0}), "/"), None);
    }
}
