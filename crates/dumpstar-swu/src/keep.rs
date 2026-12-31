//! What the catalog already holds outranks a later official page: ids never
//! change once stored, and a field the page no longer carries keeps its value.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{OptionalExtension, Transaction, params};

use crate::error::{CatalogError, Result};
use crate::record::{CardRecord, CatalogPayload, PrintingRecord};

pub(crate) fn keep_stored(tx: &Transaction, payload: &mut CatalogPayload) -> Result<()> {
    keep_printings(tx, &mut payload.printings)?;
    keep_cards(tx, payload)?;
    for c in &mut payload.cards {
        keep_upgrade_stats(tx, c)?;
    }
    Ok(())
}

/// The card list's own ids: 24 hex digits, where a `cardUid` is a short number.
fn is_list_id(id: &str) -> bool {
    id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn keep_printings(tx: &Transaction, printings: &mut [PrintingRecord]) -> Result<()> {
    let listed: BTreeSet<String> = printings.iter().map(|p| p.printing_id.clone()).collect();
    for p in printings {
        let slot: Option<(String, String)> = tx
            .query_row(
                "SELECT set_code, number FROM printings WHERE printing_id = ?1",
                [&p.printing_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match slot {
            Some((set, number)) if p.provisional_id => {
                if !is_list_id(&p.printing_id)
                    && (set, number) != (p.set_code.clone(), p.number.clone())
                {
                    return Err(CatalogError::Source(format!(
                        "refusing the page: the new id {} is another printing's cardUid",
                        p.printing_id
                    )));
                }
            }
            Some(_) => {}
            // The same printing under another id: a new one takes the stored id,
            // and a `cardUid` given later to a printing stored under the list's
            // id does not replace it.
            None => {
                let held: Vec<String> = tx
                    .prepare(
                        "SELECT printing_id FROM printings
                          WHERE set_code = ?1 AND number = ?2 AND variant = ?3 AND finish = ?4
                            AND (variant_code = ?5 OR variant_code = '' OR ?5 = '')
                          ORDER BY variant_code, printing_id",
                    )?
                    .query_map(
                        params![p.set_code, p.number, p.variant, p.finish, p.variant_code],
                        |r| r.get(0),
                    )?
                    .collect::<rusqlite::Result<_>>()?;
                if let Some(id) = held
                    .into_iter()
                    .find(|id| !listed.contains(id) && (p.provisional_id || is_list_id(id)))
                {
                    p.official_card_uid = Some(id.clone());
                    p.printing_id = id;
                }
            }
        }
        let stored: Option<(Option<String>, String)> = tx
            .query_row(
                "SELECT artist, variant_code FROM printings WHERE printing_id = ?1",
                [&p.printing_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((artist, variant_code)) = stored {
            if p.artist.is_none() {
                p.artist = artist;
            }
            if p.variant_code.is_empty() {
                p.variant_code = variant_code;
            }
        }
    }
    Ok(())
}

/// A stored printing stays on its card. A card the catalog has not seen under
/// the page's id takes the id it is already held under: by one of its
/// printings, else by name (an old name-derived id keeps its decks).
fn keep_cards(tx: &Transaction, payload: &mut CatalogPayload) -> Result<()> {
    let mut held_by = BTreeMap::<String, BTreeSet<String>>::new();
    let mut stored = BTreeMap::new();
    for p in &payload.printings {
        let card: Option<String> = tx
            .query_row(
                "SELECT card_id FROM printings WHERE printing_id = ?1",
                [&p.printing_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(card) = card {
            held_by
                .entry(p.card_id.clone())
                .or_default()
                .insert(card.clone());
            stored.insert(p.printing_id.clone(), card);
        }
    }
    let mut moves = BTreeMap::new();
    let mut copies = Vec::new();
    for c in &mut payload.cards {
        let held = held_by.remove(&c.card_id).unwrap_or_default();
        let known = tx
            .prepare("SELECT 1 FROM cards WHERE card_id = ?1")?
            .exists([&c.card_id])?;
        let target = match (known, held.first()) {
            (true, _) => None,
            (false, Some(id)) => Some(id.clone()),
            (false, None) => tx
                .query_row(
                    "SELECT card_id FROM cards
                      WHERE name = ?1 AND subtitle IS ?2 AND card_type IS ?3
                      ORDER BY card_id LIMIT 1",
                    params![c.name, c.subtitle, c.card_type],
                    |r| r.get(0),
                )
                .optional()?,
        };
        if let Some(target) = target {
            moves.insert(c.card_id.clone(), target.clone());
            c.card_id = target;
        }
        // Every other id its printings stay on is the same card, and is kept
        // as current as this one.
        for id in held.into_iter().filter(|id| *id != c.card_id) {
            copies.push(CardRecord {
                card_id: id,
                ..c.clone()
            });
        }
    }
    payload.cards.extend(copies);
    for p in &mut payload.printings {
        if let Some(card) = stored.get(&p.printing_id).or_else(|| moves.get(&p.card_id)) {
            p.card_id = card.clone();
        }
    }
    Ok(())
}

/// The line an upgrade's printed stats are written as.
fn is_stat_line(line: &str) -> bool {
    line.strip_prefix("Attached unit gets ")
        .and_then(|rest| rest.strip_suffix('.'))
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(p, h)| {
            [p, h]
                .iter()
                .all(|n| n.starts_with(['+', '-']) && n[1..].parse::<u32>().is_ok())
        })
}

fn keep_upgrade_stats(tx: &Transaction, c: &mut CardRecord) -> Result<()> {
    if c.card_type.as_deref() != Some("Upgrade") {
        return Ok(());
    }
    let stored: Option<Option<String>> = tx
        .query_row(
            "SELECT rules_text FROM cards WHERE card_id = ?1",
            [&c.card_id],
            |r| r.get(0),
        )
        .optional()?;
    let now = c.rules_text.clone().unwrap_or_default();
    if now.lines().any(is_stat_line) {
        return Ok(());
    }
    let Some(line) = stored
        .flatten()
        .and_then(|t| t.lines().rfind(|l| is_stat_line(l)).map(str::to_string))
    else {
        return Ok(());
    };
    let text = if now.is_empty() {
        line
    } else {
        format!("{now}\n{line}")
    };
    c.mechanics = crate::mechanics::mechanics_of(c.card_type.as_deref(), Some(&text));
    c.rules_text = Some(text);
    Ok(())
}
