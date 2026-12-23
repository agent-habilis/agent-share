//! Who is on a share's mesh, read off the meta document and the engine's
//! roster together.
//!
//! Two sources have to meet here, and they are keyed differently on purpose.
//! The meta view is keyed by the **author key** (lowercase hex), because each
//! key writes only its own signed slice. A nickname is a label that two keys can share, so it no
//! longer names a slot. The roster of who is actually present is keyed by author key
//! too. But a *card* identifies its peer by **endpoint id**, which is what a
//! mount session can be addressed by.
//!
//! So: join on the author key, key the result by the endpoint. An earlier
//! attempt at this filtered an endpoint-keyed book against a name-keyed
//! roster — a comparison that is empty by construction, which read as "every
//! peer has left" and hid live ones. The author key is *evidence* of presence;
//! the endpoint is *identity* for the mount; neither substitutes for the other.
//!
//! Deliberately free of the engine: this takes plain hex keys and cards, so
//! it is testable without standing a node up, and it carries no clock, which
//! is what keeps it usable from `wasm32-unknown-unknown` (`Instant::now`
//! panics there).

use std::collections::{BTreeMap, BTreeSet};

use crate::client::PeerCard;

/// One `<key>/card` entry, with the author key it was published under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetaEntry {
    /// The author key (lowercase hex) the document keys this card by. New per
    /// join, so it is only ever used to look the peer up in the roster — never
    /// as the identity a mount addresses.
    pub key: String,
    pub card: PeerCard,
}

/// Read the card of each author out of the meta view, where each author's own slice sits under its
/// key.
///
/// Tolerant on purpose, and each tolerance costs exactly one peer rather than
/// the roster: an entry with no card yet (a peer that joined but has not
/// published), a card this build cannot parse (a peer on an older or newer
/// shape), and a card explicitly set to `null` (the leave-time retraction a
/// departing peer writes over its own entry) are all skipped.
#[must_use]
pub fn entries_from_meta(doc: &serde_json::Value) -> Vec<MetaEntry> {
    let Some(peers) = doc.as_object() else {
        return Vec::new();
    };
    peers
        .iter()
        .filter_map(|(key, peer)| {
            let card = PeerCard::from_card_value(peer.get("card")?)?;
            Some(MetaEntry {
                key: key.clone(),
                card,
            })
        })
        .collect()
}

/// The cards of peers the engine currently counts as present.
///
/// `live` is the set of author keys on the roster with the idle ones already
/// removed — the same set the engine's own peer count is taken from, which is
/// what makes a list built here agree with that count instead of merely
/// resembling it.
///
/// A card whose author key is not on the roster is dropped. That covers a peer
/// that left, one evicted for silence, and the historical entries anti-entropy
/// hands a fresh joiner — all without a timer of our own, because the engine
/// has already made that judgement and we are reading it rather than repeating
/// it. The converse, a roster key that has published no card, yields
/// nothing here; a peer we cannot describe is not a row.
///
/// One endpoint published under two keys collapses to one entry, which is the
/// desired reading: it is one peer. The survivor is chosen by key order
/// so that two callers, or one caller twice, agree — a plain map insert over
/// an unordered document picks an arbitrary winner that changes between
/// rebuilds.
#[must_use]
pub fn live_cards(entries: &[MetaEntry], live: &BTreeSet<String>) -> Vec<PeerCard> {
    let mut by_endpoint: BTreeMap<&str, (&str, &PeerCard)> = BTreeMap::new();
    for entry in entries {
        if !live.contains(entry.key.as_str()) {
            continue;
        }
        by_endpoint
            .entry(entry.card.endpoint.as_str())
            .and_modify(|held| {
                if entry.key.as_str() < held.0 {
                    *held = (entry.key.as_str(), &entry.card);
                }
            })
            .or_insert((entry.key.as_str(), &entry.card));
    }
    by_endpoint
        .into_values()
        .map(|(_, card)| card.clone())
        .collect()
}

/// What a mesh driver publishes for readers outside its event loop.
///
/// Two views of one snapshot, and which one a caller wants is a real choice.
/// A peer list wants [`Self::present`]: a card whose author the engine no
/// longer counts is a peer that is gone, and showing it is the defect this
/// split exists to close. A reader looking for bytes wants [`Self::all`]:
/// hiding a source that turns out to be alive costs a stalled download, which
/// is far worse than one stale row.
///
/// Held by both clients. The driver lives inside the engine's event loop and
/// is unreachable from the outside, so the loop writes here and everything
/// else reads.
#[derive(Default, Debug)]
pub struct Roster {
    /// Every `/peers/<key>/card` in the meta document, departed peers
    /// included. Nothing deletes an entry, so this only grows.
    entries: Vec<MetaEntry>,
    /// Author keys the engine counts as present, with the idle ones already
    /// dropped — the same set its peer count is taken from, which is what
    /// makes a list built here agree with that count.
    present: BTreeSet<String>,
}

impl Roster {
    #[must_use]
    pub fn new(entries: Vec<MetaEntry>, present: BTreeSet<String>) -> Self {
        Self { entries, present }
    }

    /// Cards of the peers that are here.
    #[must_use]
    pub fn present(&self) -> Vec<PeerCard> {
        live_cards(&self.entries, &self.present)
    }

    /// Every card the document holds, present or not.
    #[must_use]
    pub fn all(&self) -> Vec<PeerCard> {
        self.entries
            .iter()
            .map(|entry| entry.card.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{MetaEntry, Roster, entries_from_meta, live_cards};
    use crate::client::PeerCard;

    fn card(endpoint: &str) -> PeerCard {
        PeerCard::new(
            endpoint,
            "0.1.0",
            "rust",
            "unicast",
            Some("consumer".to_owned()),
        )
    }

    fn entry(key: &str, endpoint: &str) -> MetaEntry {
        MetaEntry {
            key: key.to_owned(),
            card: card(endpoint),
        }
    }

    fn live(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn meta(entries: &[(&str, serde_json::Value)]) -> serde_json::Value {
        let view: serde_json::Map<String, serde_json::Value> = entries
            .iter()
            .map(|(key, body)| ((*key).to_owned(), body.clone()))
            .collect();
        serde_json::Value::Object(view)
    }

    /// The author key is the join key, so it has to survive the parse. The
    /// previous readers threw it away and re-keyed by endpoint, which left
    /// nothing to compare a key-keyed roster against.
    #[test]
    fn the_parse_keeps_the_name_a_card_was_published_under() {
        let doc = meta(&[(
            "alice",
            serde_json::json!({ "card": card("ep-a").to_card_value() }),
        )]);
        let entries = entries_from_meta(&doc);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, "alice");
        assert_eq!(entries[0].card.endpoint, "ep-a");
    }

    /// Every tolerance costs one peer and never the roster.
    #[test]
    fn a_peer_this_build_cannot_read_costs_only_that_peer() {
        let doc = meta(&[
            ("no-card-yet", serde_json::json!({})),
            (
                "retracted",
                serde_json::json!({ "card": serde_json::Value::Null }),
            ),
            (
                "gibberish",
                serde_json::json!({ "card": { "nonsense": true } }),
            ),
            (
                "alice",
                serde_json::json!({ "card": card("ep-a").to_card_value() }),
            ),
        ]);
        let entries = entries_from_meta(&doc);
        let names: Vec<&str> = entries.iter().map(|entry| entry.key.as_str()).collect();
        assert_eq!(names, vec!["alice"]);
    }

    /// An empty or shapeless document is an empty roster, not a panic.
    #[test]
    fn a_document_with_no_peers_yields_nothing() {
        let from_object = entries_from_meta(&serde_json::json!({}));
        assert!(from_object.is_empty(), "{from_object:?}");
        let from_number = entries_from_meta(&serde_json::json!(7));
        assert!(from_number.is_empty(), "{from_number:?}");
    }

    /// The fix, stated directly: presence comes from the roster, so a card
    /// belonging to a peer the engine no longer counts is not a row. This is
    /// what stops the list growing forever while the count stays right.
    #[test]
    fn a_card_whose_peer_is_gone_from_the_roster_is_dropped() {
        let entries = [entry("alice", "ep-a"), entry("ghost", "ep-gone")];
        let cards = live_cards(&entries, &live(&["alice"]));
        let endpoints: Vec<&str> = cards.iter().map(|card| card.endpoint.as_str()).collect();
        assert_eq!(endpoints, vec!["ep-a"]);
    }

    /// And the converse, so the filter cannot be mistaken for a whitelist: a
    /// peer on the roster that has published nothing yet is not a row either.
    #[test]
    fn a_roster_name_with_no_card_yields_nothing() {
        let found = live_cards(&[], &live(&["alice"]));
        assert!(found.is_empty(), "{found:?}");
    }

    /// Two author keys, one machine. It is one peer, and both readings of the
    /// document must agree on which card describes it — an unordered insert
    /// picks a winner that changes between rebuilds.
    #[test]
    fn one_peer_under_two_keys_collapses_the_same_way_every_time() {
        let forwards = [entry("alpha", "ep-a"), entry("omega", "ep-a")];
        let backwards = [entry("omega", "ep-a"), entry("alpha", "ep-a")];
        let names = live(&["alpha", "omega"]);
        let one = live_cards(&forwards, &names);
        let other = live_cards(&backwards, &names);
        assert_eq!(one.len(), 1, "two names for one endpoint is one peer");
        assert_eq!(one, other, "the survivor must not depend on document order");
    }

    /// Nothing on the roster means nothing to show — not "show everything".
    #[test]
    fn an_empty_roster_shows_nobody() {
        let entries = [entry("alice", "ep-a")];
        let found = live_cards(&entries, &BTreeSet::new());
        assert!(found.is_empty(), "{found:?}");
    }

    fn book() -> Roster {
        Roster::new(
            vec![entry("alice", "ep-a"), entry("ghost", "ep-gone")],
            live(&["alice"]),
        )
    }

    /// The whole point of the split: one snapshot answers both questions
    /// differently, so a caller picks by what it is about to do.
    #[test]
    fn the_two_views_disagree_about_a_peer_that_left() {
        let endpoints = |cards: Vec<PeerCard>| {
            cards
                .into_iter()
                .map(|card| card.endpoint)
                .collect::<Vec<_>>()
        };
        assert_eq!(endpoints(book().present()), vec!["ep-a"]);
        assert_eq!(endpoints(book().all()), vec!["ep-a", "ep-gone"]);
    }

    /// A driver that has not run yet answers "nobody", not a panic — the
    /// browser seeds one of these before its event loop starts.
    #[test]
    fn a_book_nobody_has_filled_in_is_empty() {
        let empty = Roster::default();
        let present = empty.present();
        assert!(present.is_empty(), "{present:?}");
        let all = empty.all();
        assert!(all.is_empty(), "{all:?}");
    }
}
