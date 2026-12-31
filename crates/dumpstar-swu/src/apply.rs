//! The apply step: parse landed bytes and fold them into the catalog.
//!
//! Idempotent at two levels. A payload whose hash is already in
//! `applied_payloads` is skipped outright. A payload with a *new* hash but
//! identical content (the same catalog re-serialised) still writes nothing,
//! because every upsert is guarded by "only when a column differs" and prices
//! are insert-if-absent. The report counts rows actually written.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{OptionalExtension, Transaction, params};

use crate::Catalog;
use crate::crosswalk::{self, OfficialPrinting};
use crate::error::{CatalogError, Result};
use crate::landing::Provenance;
use crate::record::{AlarmRecord, CardRecord, CatalogPayload, FORMAT};
use crate::swu::{self, CrawlMarker};
use crate::tcgcsv;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ApplyReport {
    /// The payload's hash was already applied; nothing was parsed.
    pub already_applied: bool,
    pub sets: usize,
    pub cards: usize,
    pub printings: usize,
    pub crosswalk: usize,
    pub prices: usize,
    /// Price rows addressed by a tcgcsv (productId, subTypeName) no printing
    /// carries. Counted, not dropped silently: the unmatched-printing alarm
    /// reads this.
    pub unmatched_prices: usize,
    pub rarities: usize,
    pub formats: usize,
    pub format_rules: usize,
    pub legality: usize,
    pub groups: usize,
    pub products: usize,
    /// Alarm rows written or removed.
    pub alarms: usize,
    /// Official token backs and tcgcsv `X // Shield` products: handled, counted.
    pub token_backs: usize,
    /// Price rows for sealed products; they belong to the sealed-product series.
    pub sealed_prices: usize,
    /// Price rows for products a shared promo group lists for other sets.
    pub ignored_prices: usize,
    pub sync_state: usize,
}

impl ApplyReport {
    /// Whether the apply wrote no catalog row at all.
    pub fn is_noop(&self) -> bool {
        self.already_applied
            || (self.sets
                + self.cards
                + self.printings
                + self.crosswalk
                + self.prices
                + self.sealed_prices
                + self.rarities
                + self.formats
                + self.format_rules
                + self.legality
                + self.groups
                + self.products
                + self.alarms
                + self.sync_state
                == 0)
    }
}

/// `UPDATE ... WHERE` guard: true when any listed column differs from the
/// incoming row, NULL-safe.
fn differs(cols: &[&str]) -> String {
    cols.iter()
        .map(|c| format!("{c} IS NOT excluded.{c}"))
        .collect::<Vec<_>>()
        .join(" OR ")
}

/// The aspects to write for `c`. Only a Standard entry knows the printed
/// order; another entry listing the same aspects keeps the stored order.
fn aspects_to_store(tx: &Transaction, c: &CardRecord) -> Result<Vec<String>> {
    if c.from_standard {
        return Ok(c.aspects.clone());
    }
    let stored: Option<String> = tx
        .query_row(
            "SELECT aspects FROM cards WHERE card_id = ?1",
            [&c.card_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(Ok(stored)) = stored.map(|s| serde_json::from_str::<Vec<String>>(&s)) else {
        return Ok(c.aspects.clone());
    };
    let (mut a, mut b) = (stored.clone(), c.aspects.clone());
    a.sort();
    b.sort();
    Ok(if a == b { stored } else { c.aspects.clone() })
}

/// What this build derives from a source's payload. Raise a source's number
/// whenever `apply` starts writing something more from it: payloads already
/// applied under the old number are applied again from landed raw
/// ([`Catalog::reapply_landed`]).
const DERIVATIONS: &[(&str, u32)] = &[
    // 2: sealed_images rows (sp-ld1o9n).
    (swu::SRC_PRODUCTS, 2),
    // 2: aspects keep the Standard entry's printed order (sp-mmro2r).
    // 3: Weekly Play and Event Exclusive Hyperspace printings are filed in the
    // set's promo code by the TCGplayer group that sells them (sp-sv0ys9).
    // 4: a foil printing never keeps its foil scan (sp-stvf9v).
    // 5: a foil with no Normal at its number keeps its own scan (sp-u6tc6b).
    // 6: cards.keywords, is_unique and epic_action, columns added in place to a
    // catalog whose payloads were already applied (sp-nb4vqy).
    // 7: a base's epic_action is read from its text (sp-qnkbmh).
    // 8: leader sides, stripped icon spaces, keyword values and Anakin's
    // aspects (sp-8p9a57, which landed without a bump and so never reached the
    // stored rows).
    // 9: Support and Plot are known keywords (sp-pljdpa).
    // 10: a keyword the card gives itself under a condition is its own, not
    // granted (sp-voif2q).
    // 11: one keyword rule for every card: own (conditional when under a
    // condition), granted to another unit, or removed and so not recorded
    // (sp-gww4nf).
    // 12: "this unit gains each of the following keywords" lists the card's own
    // (sp-eu0o9a).
    // 13: aspect icons written "[Heroism] [Heroism]", no space before "]"
    // (sp-td6hi1).
    // 14: Fortify is a known keyword; a card that only mentions Raid or Restore
    // owes no number; the alarms of an earlier derivation are cleared (sp-h41oq8).
    // 15: cards.mechanics (sp-iz2vmf).
    // 16: Weakness and Credit tokens, distributing tokens, "Experience or Shield
    // token", named token units, "that many", having taken the initiative, and
    // the Force trait are classified (sp-mlmq3w).
    (swu::SRC_OFFICIAL, 16),
];

pub fn derivation_version(source: &str) -> u32 {
    DERIVATIONS
        .iter()
        .find(|(s, _)| *s == source)
        .map_or(1, |(_, v)| *v)
}

pub fn apply(catalog: &mut Catalog, bytes: &[u8], prov: &Provenance) -> Result<ApplyReport> {
    apply_at(catalog, bytes, prov, derivation_version(&prov.source))
}

/// [`apply`] as a build whose derivation of `prov.source` is `derivation`.
pub fn apply_at(
    catalog: &mut Catalog,
    bytes: &[u8],
    prov: &Provenance,
    derivation: u32,
) -> Result<ApplyReport> {
    let tx = catalog.conn.transaction()?;
    let key = prov.applied_key_at(derivation);
    let seen = tx
        .prepare("SELECT 1 FROM applied_payloads WHERE payload_hash = ?1")?
        .exists([&key])?;
    if seen {
        return Ok(ApplyReport {
            already_applied: true,
            ..Default::default()
        });
    }
    let report = match prov.source.as_str() {
        swu::SRC_OFFICIAL => {
            let mut page = crate::official::parse_page(bytes)?;
            let mut known = BTreeMap::new();
            for c in page
                .payload
                .cards
                .iter()
                .filter(|c| c.card_id.starts_with(crate::official::PLACEHOLDER))
            {
                let hit: Option<String> = tx
                    .query_row(
                        "SELECT card_id FROM cards WHERE card_id NOT LIKE 'n:%' AND name = ?1 AND subtitle IS ?2 LIMIT 1",
                        params![c.name, c.subtitle],
                        |row| row.get(0),
                    )
                    .ok();
                if let Some(h) = hit {
                    known.insert(crate::official::card_name_key(c), h);
                }
            }
            crate::official::remap_cards(&mut page.payload, &known);
            if page.card_list {
                crate::keep::keep_stored(&tx, &mut page.payload)?;
            }
            let mut r = apply_payload(&tx, &page.payload)?;
            // A card or set this page derives afresh no longer carries the alarm
            // an earlier derivation raised for it, unless the page raises it again.
            let raised: BTreeSet<(&str, &str)> = page
                .payload
                .alarms
                .iter()
                .map(|a| (a.kind.as_str(), a.key.as_str()))
                .collect();
            let derived = page
                .payload
                .cards
                .iter()
                .map(|c| ("official_unparseable_keyword", c.card_id.as_str()))
                .chain(
                    page.payload
                        .sets
                        .iter()
                        .map(|s| ("unmapped_set_category", s.set_code.as_str())),
                );
            for (kind, key) in derived {
                if !raised.contains(&(kind, key)) {
                    r.alarms += tx.execute(
                        "DELETE FROM alarms WHERE kind = ?1 AND key = ?2",
                        params![kind, key],
                    )?;
                }
            }
            for p in &page.payload.printings {
                r.alarms += tx.execute(
                    "DELETE FROM alarms WHERE kind = 'official_bad_record' AND key = ?1",
                    [&p.printing_id],
                )?;
            }
            prefer_normal_images(&tx)?;
            rejoin(&tx, &mut r)?;
            r
        }
        swu::SRC_OFFICIAL_CRAWL => {
            let m: CrawlMarker = serde_json::from_slice(bytes)?;
            let mut r = ApplyReport::default();
            if let Some(s) = &m.updated_since {
                r.sync_state += advance(&tx, swu::KEY_OFFICIAL_SINCE, s)?;
            }
            r.sync_state += advance(&tx, swu::KEY_OFFICIAL_CRAWLED_ON, &m.crawled_on)?;
            r
        }
        swu::SRC_GROUPS => {
            let mut r = ApplyReport::default();
            for g in tcgcsv::parse_groups(bytes)? {
                r.groups += tx.execute(
                    "INSERT INTO tcgcsv_groups (group_id, name, abbreviation) VALUES (?1,?2,?3)
                     ON CONFLICT(group_id) DO UPDATE SET name=excluded.name, abbreviation=excluded.abbreviation
                     WHERE name IS NOT excluded.name OR abbreviation IS NOT excluded.abbreviation",
                    params![g.group_id, g.name, g.abbreviation],
                )?;
                if let Some(d) = &g.published_on {
                    r.groups += tx.execute(
                        "INSERT INTO tcgcsv_group_dates (group_id, published_on) VALUES (?1,?2)
                         ON CONFLICT(group_id) DO UPDATE SET published_on=excluded.published_on
                         WHERE published_on IS NOT excluded.published_on",
                        params![g.group_id, d],
                    )?;
                }
            }
            rejoin(&tx, &mut r)?;
            r
        }
        swu::SRC_PRODUCTS => {
            let mut r = ApplyReport::default();
            for p in tcgcsv::parse_products(bytes)? {
                r.products += tx.execute(
                    "INSERT INTO tcgcsv_products (product_id, group_id, name, number) VALUES (?1,?2,?3,?4)
                     ON CONFLICT(product_id) DO UPDATE SET group_id=excluded.group_id, name=excluded.name, number=excluded.number
                     WHERE group_id IS NOT excluded.group_id OR name IS NOT excluded.name OR number IS NOT excluded.number",
                    params![p.product_id, p.group_id, p.name, p.number],
                )?;
            }
            for (id, url) in tcgcsv::parse_sealed_images(bytes)? {
                tx.execute(
                    "INSERT INTO sealed_images (product_id, source_url) VALUES (?1, ?2)
                     ON CONFLICT(product_id) DO UPDATE
                       SET source_url = excluded.source_url, retrieved_on = NULL, file = NULL
                     WHERE source_url IS NOT excluded.source_url",
                    params![id, url],
                )?;
            }
            rejoin(&tx, &mut r)?;
            r
        }
        swu::SRC_PRICES => {
            let day = prov.as_of.as_deref().ok_or_else(|| {
                CatalogError::Source("a tcgcsv price payload carries no day".into())
            })?;
            let mut payload = CatalogPayload::empty();
            payload.prices = tcgcsv::parse_prices(bytes, day)?;
            apply_payload(&tx, &payload)?
        }
        swu::SRC_LAST_UPDATED => {
            let stamp = String::from_utf8_lossy(bytes).trim().to_string();
            ApplyReport {
                sync_state: advance(&tx, swu::KEY_TCGCSV_LAST_UPDATED, &stamp)?,
                ..Default::default()
            }
        }
        _ => {
            let payload: CatalogPayload = serde_json::from_slice(bytes)?;
            if payload.format != FORMAT {
                return Err(CatalogError::Format(payload.format));
            }
            apply_payload(&tx, &payload)?
        }
    };
    tx.execute(
        "INSERT OR IGNORE INTO applied_payloads (payload_hash, source, url) VALUES (?1, ?2, ?3)",
        params![key, prov.source, prov.url],
    )?;
    tx.commit()?;
    Ok(report)
}

fn apply_payload(tx: &Transaction, p: &CatalogPayload) -> Result<ApplyReport> {
    apply_payload_in(tx, p, false)
}

/// The kit-owned layout (`kit`): the crosswalk goes to the kit's
/// `printing_source_id` (column `sub_type`), and prices are the kit's to record,
/// so the payload's price rows are not touched.
pub(crate) fn apply_payload_in(
    tx: &Transaction,
    p: &CatalogPayload,
    kit: bool,
) -> Result<ApplyReport> {
    let mut r = ApplyReport::default();

    let sql = format!(
        "INSERT INTO sets (set_code, name, release_date, sort_order, category) VALUES (?1,?2,?3,?4,?5)
         ON CONFLICT(set_code) DO UPDATE SET name=excluded.name,
           release_date=COALESCE(excluded.release_date, release_date), sort_order=excluded.sort_order,
           category=excluded.category
         WHERE {}",
        "(name IS NOT excluded.name OR sort_order IS NOT excluded.sort_order \
          OR category IS NOT excluded.category \
          OR (excluded.release_date IS NOT NULL AND release_date IS NOT excluded.release_date))"
    );
    for s in &p.sets {
        r.sets += tx.execute(
            &sql,
            params![s.set_code, s.name, s.release_date, s.sort_order, s.category],
        )?;
    }

    let cols = [
        "name",
        "subtitle",
        "card_type",
        "cost",
        "power",
        "hp",
        "aspects",
        "traits",
        "arenas",
        "rules_text",
        "keywords",
        "is_unique",
        "epic_action",
        "mechanics",
    ];
    let sql = format!(
        "INSERT INTO cards (card_id, name, subtitle, card_type, cost, power, hp, aspects, traits, arenas, rules_text, keywords, is_unique, epic_action, mechanics)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)
         ON CONFLICT(card_id) DO UPDATE SET {}
         WHERE {}",
        cols.iter().map(|c| format!("{c}=excluded.{c}")).collect::<Vec<_>>().join(", "),
        differs(&cols)
    );
    for c in &p.cards {
        let aspects = aspects_to_store(tx, c)?;
        let changed = tx.execute(
            &sql,
            params![
                c.card_id,
                c.name,
                c.subtitle,
                c.card_type,
                c.cost,
                c.power,
                c.hp,
                serde_json::to_string(&aspects)?,
                serde_json::to_string(&c.traits)?,
                serde_json::to_string(&c.arenas)?,
                c.rules_text,
                serde_json::to_string(&c.keywords)?,
                c.unique,
                c.epic_action,
                serde_json::to_string(&c.mechanics)?,
            ],
        )?;
        if changed > 0 {
            tx.execute("DELETE FROM card_search WHERE card_id = ?1", [&c.card_id])?;
            tx.execute(
                "INSERT INTO card_search (card_id, name, subtitle, rules_text, traits)
                 VALUES (?1,?2,?3,?4,?5)",
                params![
                    c.card_id,
                    c.name,
                    c.subtitle,
                    c.rules_text,
                    c.traits.join(" ")
                ],
            )?;
        }
        r.cards += changed;
        match &c.rules_html {
            Some(html) => {
                tx.execute(
                    "INSERT INTO card_text_styled (card_id, html) VALUES (?1, ?2)
                     ON CONFLICT(card_id) DO UPDATE SET html = excluded.html
                     WHERE html IS NOT excluded.html",
                    params![c.card_id, html],
                )?;
            }
            None => {
                tx.execute(
                    "DELETE FROM card_text_styled WHERE card_id = ?1",
                    [&c.card_id],
                )?;
            }
        }
    }

    let cols = [
        "card_id",
        "set_code",
        "number",
        "variant",
        "variant_code",
        "finish",
        "rarity",
        "artist",
        "image_url",
        "back_image_url",
    ];
    let sql = format!(
        "INSERT INTO printings (printing_id, card_id, set_code, number, variant, variant_code, finish, rarity, artist, image_url, back_image_url)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
         ON CONFLICT(printing_id) DO UPDATE SET {}
         WHERE {}",
        cols.iter().map(|c| format!("{c}=excluded.{c}")).collect::<Vec<_>>().join(", "),
        differs(&cols)
    );
    let xw = if kit {
        "INSERT INTO printing_source_id (source, source_id, sub_type, printing_id)
              VALUES (?1,?2,?3,?4)
              ON CONFLICT(source, source_id, sub_type) DO UPDATE SET printing_id=excluded.printing_id
              WHERE printing_id IS NOT excluded.printing_id"
    } else {
        "INSERT INTO printing_source_id (source, source_id, sub_type_name, printing_id)
              VALUES (?1,?2,?3,?4)
              ON CONFLICT(source, source_id, sub_type_name) DO UPDATE SET printing_id=excluded.printing_id
              WHERE printing_id IS NOT excluded.printing_id"
    };
    for pr in &p.printings {
        r.printings += tx.execute(
            &sql,
            params![
                pr.printing_id,
                pr.card_id,
                pr.set_code,
                pr.number,
                pr.variant,
                pr.variant_code,
                pr.finish,
                pr.rarity,
                pr.artist,
                pr.image_url,
                pr.back_image_url
            ],
        )?;
        if let Some(uid) = &pr.official_card_uid {
            r.crosswalk += tx.execute(xw, params!["official", uid, pr.finish, pr.printing_id])?;
        }
        if let (false, Some(pid), Some(sub)) = (kit, pr.tcgcsv_product_id, &pr.tcgcsv_sub_type_name)
        {
            r.crosswalk +=
                tx.execute(xw, params!["tcgcsv", pid.to_string(), sub, pr.printing_id])?;
        }
    }

    for m in &p.rarities {
        r.rarities += tx.execute(
            "INSERT INTO rarity_marks (name, character, color, sort_value) VALUES (?1,?2,?3,?4)
             ON CONFLICT(name) DO UPDATE SET character=excluded.character, color=excluded.color,
               sort_value=excluded.sort_value
             WHERE character IS NOT excluded.character OR color IS NOT excluded.color
               OR sort_value IS NOT excluded.sort_value",
            params![m.name, m.character, m.color, m.sort_value],
        )?;
    }
    for f in &p.formats {
        r.formats += tx.execute(
            "INSERT INTO formats (format_id, name) VALUES (?1,?2)
             ON CONFLICT(format_id) DO UPDATE SET name=excluded.name WHERE name IS NOT excluded.name",
            params![f.format_id, f.name],
        )?;
        for (k, v) in &f.rules {
            r.format_rules += tx.execute(
                "INSERT INTO format_rules (format_id, rule_key, rule_value) VALUES (?1,?2,?3)
                 ON CONFLICT(format_id, rule_key) DO UPDATE SET rule_value=excluded.rule_value
                 WHERE rule_value IS NOT excluded.rule_value",
                params![f.format_id, k, v],
            )?;
        }
    }
    for l in &p.legality {
        r.legality += tx.execute(
            "INSERT INTO card_legality (format_id, card_id, status) VALUES (?1,?2,?3)
             ON CONFLICT(format_id, card_id) DO UPDATE SET status=excluded.status
             WHERE status IS NOT excluded.status",
            params![l.format_id, l.card_id, l.status],
        )?;
    }

    // A product is linked under the sub type its prices arrive as, which the
    // join cannot know before the first day it is priced: join again once a
    // sub type is new, so that day's prices land on the link they belong to.
    if kit {
        return Ok(r);
    }
    let mut new_sub_type = false;
    for pr in &p.prices {
        new_sub_type |= tx.execute(
            "INSERT OR IGNORE INTO tcgcsv_sub_types (product_id, sub_type_name) VALUES (?1,?2)",
            params![pr.tcgcsv_product_id, pr.tcgcsv_sub_type_name],
        )? > 0;
    }
    if new_sub_type {
        rejoin(tx, &mut r)?;
    }
    for pr in &p.prices {
        let printing: Option<String> = tx
            .query_row(
                "SELECT printing_id FROM printing_source_id
                 WHERE source='tcgcsv' AND source_id=?1 AND sub_type_name=?2",
                params![pr.tcgcsv_product_id.to_string(), pr.tcgcsv_sub_type_name],
                |row| row.get(0),
            )
            .ok();
        let Some(printing) = printing else {
            // A product already alarmed (no official printing, ambiguous, an
            // unlisted promo) is reported once, as the product.
            let alarmed: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM alarms WHERE key = ?1 AND kind IN
                   ('tcgcsv_without_official', 'ambiguous_tcgcsv', 'tcgcsv_unlisted_promo'))",
                [pr.tcgcsv_product_id.to_string()],
                |row| row.get(0),
            )?;
            if alarmed {
                r.unmatched_prices += 1;
                continue;
            }
            let product: Option<(Option<String>, i64, String)> = tx
                .query_row(
                    "SELECT number, group_id, name FROM tcgcsv_products WHERE product_id = ?1",
                    [pr.tcgcsv_product_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .ok();
            match product {
                Some((None, ..)) => {
                    r.sealed_prices += tx.execute(
                        "INSERT OR IGNORE INTO sealed_prices
                           (tcgplayer_product_id, low_price, mid_price, high_price,
                            market_price, direct_low_price, observed_at)
                         VALUES (?1,?2,?3,?4,?5,?6,?7)",
                        params![
                            pr.tcgcsv_product_id,
                            pr.low,
                            pr.mid,
                            pr.high,
                            pr.market,
                            pr.direct_low,
                            pr.observed_on
                        ],
                    )?
                }
                Some((Some(n), ..)) if crosswalk::is_token_back_number(&n) => r.token_backs += 1,
                Some((_, g, name))
                    if tcgcsv::group_info(g).is_some_and(|i| tcgcsv::is_ignored(&i, &name)) =>
                {
                    r.ignored_prices += 1
                }
                _ => {
                    r.unmatched_prices += 1;
                    r.alarms += put_alarms(
                        tx,
                        &[AlarmRecord::alarm(
                            "unmatched_price",
                            format!("{}:{}", pr.tcgcsv_product_id, pr.tcgcsv_sub_type_name),
                            format!(
                                "tcgcsv product {} ({}) priced on {} but joined to no printing",
                                pr.tcgcsv_product_id, pr.tcgcsv_sub_type_name, pr.observed_on
                            ),
                        )],
                        &[],
                    )?;
                }
            }
            continue;
        };
        r.prices += tx.execute(
            "INSERT OR IGNORE INTO prices (printing_id, source, observed_on, low, mid, high, market, direct_low)
             VALUES (?1,'tcgcsv',?2,?3,?4,?5,?6,?7)",
            params![printing, pr.observed_on, pr.low, pr.mid, pr.high, pr.market, pr.direct_low],
        )?;
    }
    r.alarms += put_alarms(tx, &p.alarms, &[])?;
    Ok(r)
}

/// Move a sync key forward; never backwards.
fn advance(tx: &Transaction, key: &str, value: &str) -> Result<usize> {
    Ok(tx.execute(
        "INSERT INTO sync_state (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value WHERE excluded.value > value",
        params![key, value],
    )?)
}

/// Upsert `alarms`; then delete every stored alarm of a kind in `replace` that
/// is not among them. Returns rows written or removed.
pub fn put_alarms(tx: &Transaction, alarms: &[AlarmRecord], replace: &[&str]) -> Result<usize> {
    let mut n = 0;
    for a in alarms {
        n += tx.execute(
            "INSERT INTO alarms (kind, key, severity, detail) VALUES (?1,?2,?3,?4)
             ON CONFLICT(kind, key) DO UPDATE SET severity=excluded.severity, detail=excluded.detail
             WHERE severity IS NOT excluded.severity OR detail IS NOT excluded.detail",
            params![a.kind, a.key, a.severity, a.detail],
        )?;
    }
    let keep: BTreeSet<(&str, &str)> = alarms
        .iter()
        .map(|a| (a.kind.as_str(), a.key.as_str()))
        .collect();
    for kind in replace {
        let existing: Vec<String> = tx
            .prepare("SELECT key FROM alarms WHERE kind = ?1")?
            .query_map([kind], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        for key in existing {
            if !keep.contains(&(*kind, key.as_str())) {
                n += tx.execute(
                    "DELETE FROM alarms WHERE kind = ?1 AND key = ?2",
                    params![kind, key],
                )?;
            }
        }
    }
    Ok(n)
}

/// Dates for sets no source carries (set_code, release_date, source), merged
/// after the source dates and only into sets still undated.
const REMEDIAL_RELEASE_DATES: &str = include_str!("../data/remedial/set-release-dates.csv");

const DATE_KINDS: &[&str] = &["set_without_release_date"];

/// Write each set's release date from the publish date of its main tcgcsv group
/// (the official API carries none), and raise a named alarm for every set that
/// still has no date, so it is never left silently NULL.
fn stamp_release_dates(tx: &Transaction, r: &mut ApplyReport) -> Result<()> {
    let set_codes: BTreeSet<String> = tx
        .prepare("SELECT set_code FROM sets")?
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let rows: Vec<(i64, Option<String>, String)> = tx
        .prepare(
            "SELECT g.group_id, g.abbreviation, d.published_on
             FROM tcgcsv_groups g JOIN tcgcsv_group_dates d USING (group_id) ORDER BY g.group_id",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut dates: BTreeMap<String, String> = BTreeMap::new();
    for (_, abbr, date) in &rows {
        if let Some(a) = abbr
            && set_codes.contains(a)
        {
            dates.insert(a.clone(), date.clone());
        }
    }
    for row in tcgcsv::group_table() {
        if row.info.kind == tcgcsv::GroupKind::Main
            && let Some((_, _, date)) = rows.iter().find(|x| x.0 == row.group_id)
        {
            dates.insert(row.info.set_code, date.clone());
        }
    }
    for (code, date) in &dates {
        r.sets += tx.execute(
            "UPDATE sets SET release_date = ?2 WHERE set_code = ?1 AND release_date IS NOT ?2",
            params![code, date],
        )?;
    }
    for line in REMEDIAL_RELEASE_DATES.lines().skip(1) {
        let mut f = line.splitn(3, ',');
        if let (Some(code), Some(date)) = (f.next(), f.next()) {
            r.sets += tx.execute(
                "UPDATE sets SET release_date = ?2 WHERE set_code = ?1 AND release_date IS NULL",
                params![code.trim(), date.trim()],
            )?;
        }
    }
    // A Weekly Play promo set (`SHDP`) is sold with its main set and takes its date.
    r.sets += tx.execute(
        "UPDATE sets SET release_date = (SELECT m.release_date FROM sets m
                WHERE m.set_code = substr(sets.set_code, 1, length(sets.set_code) - 1))
          WHERE release_date IS NULL AND category = 'Weekly Play Promos'
            AND (SELECT m.release_date FROM sets m
                  WHERE m.set_code = substr(sets.set_code, 1, length(sets.set_code) - 1)) IS NOT NULL",
        [],
    )?;
    // Yearly, convention, judge and retail exclusives are sold across a year or
    // through a partner and have no release day to record.
    let missing: Vec<(String, String)> = tx
        .prepare(
            "SELECT set_code, name FROM sets WHERE release_date IS NULL
               AND COALESCE(category, '') NOT IN ('Yearly Promos', 'Convention Exclusives',
                   'Judge Program', 'Retail & Partner Exclusives')
             ORDER BY set_code",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let alarms: Vec<AlarmRecord> = missing
        .into_iter()
        .map(|(code, name)| {
            AlarmRecord::alarm(
                "set_without_release_date",
                code,
                format!("set {name:?} has no release date in any source"),
            )
        })
        .collect();
    r.alarms += put_alarms(tx, &alarms, DATE_KINDS)?;
    Ok(())
}

/// File the official API's Hyperspace printings of Weekly Play and Event
/// Exclusive promos under the set's promo code, as the TCGplayer group that
/// sells them does. The official API files them under the main set, at numbers
/// (`1/2`) that collide with the set's own and, to the binder, take a slot over
/// its Standard printing. A printing is matched on set, number and name, so a
/// real Hyperspace printing of the main set is never taken.
fn rehome(
    tx: &Transaction,
    products: &[tcgcsv::ProductRecord],
    groups: &BTreeMap<i64, tcgcsv::GroupInfo>,
    r: &mut ApplyReport,
) -> Result<()> {
    for (promo_set, variant, name, number) in crosswalk::rehomes(products, groups) {
        let Some(main) = crosswalk::promo_set_of(&promo_set) else {
            continue;
        };
        let ids: Vec<String> = tx
            .prepare(
                "SELECT p.printing_id, p.number, c.name, c.subtitle FROM printings p
                 JOIN cards c ON c.card_id = p.card_id
                 WHERE p.set_code = ?1 AND p.variant = 'Hyperspace'",
            )?
            .query_map([main], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|(_, n, cn, sub)| {
                crosswalk::norm_number(n) == number
                    && crosswalk::name_key(&format!("{cn}{}", sub.as_deref().unwrap_or(""))) == name
            })
            .map(|(id, ..)| id)
            .collect();
        for id in ids {
            r.printings += tx.execute(
                "UPDATE OR IGNORE printings SET set_code = ?2, variant = ?3 WHERE printing_id = ?1",
                params![id, promo_set, variant],
            )?;
        }
    }
    Ok(())
}

const JOIN_KINDS: &[&str] = &[
    "official_without_tcgcsv",
    "official_unlisted",
    "tcgcsv_without_official",
    "ambiguous_tcgcsv",
    "unmapped_group",
    "tcgcsv_unlisted_promo",
    "base_listed_per_token",
    "remedial_stale",
    "remedial_conflict",
    "group_set_mismatch",
];

/// The join's own inputs, hashed: its code (and how tcgcsv groups are read), the hand-kept group table and the
/// remedial crosswalk. A catalog joined under a different one is joined stale.
fn crosswalk_rev() -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for part in [
        include_str!("crosswalk.rs"),
        include_str!("tcgcsv.rs"),
        include_str!("groups.tsv"),
        include_str!("remedial.tsv"),
        include_str!("../data/remedial/set-release-dates.csv"),
    ] {
        h.update(part.as_bytes());
        h.update([0]);
    }
    hex::encode(h.finalize())
}

fn derivation_key(source: &str) -> String {
    format!("derivation.{source}")
}

const KEY_CROSSWALK_REV: &str = "crosswalk.rev";

impl Catalog {
    /// Apply again, from the raw already landed under `raw_root`, the newest
    /// payload of each url of every source whose derivation version is past
    /// the first, when it was applied under an older version. Nothing is
    /// fetched; a payload already applied at the current version is left.
    pub fn reapply_landed(&mut self, raw_root: &std::path::Path) -> Result<usize> {
        let mut n = 0;
        for (source, v) in DERIVATIONS {
            n += self.reapply_landed_at(raw_root, source, *v)?;
        }
        self.record_derivations()?;
        Ok(n)
    }

    /// Record the derivation version of every source as in force, so "is the
    /// fix in force" is a query ([`Catalog::derivation_versions`]). The online
    /// job did this after re-applying; the offline derive does it after a night
    /// whose payloads were all applied under the current versions.
    pub fn record_derivations(&mut self) -> Result<()> {
        for (source, v) in DERIVATIONS {
            self.conn.execute(
                "INSERT INTO sync_state (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![derivation_key(source), v.to_string()],
            )?;
        }
        Ok(())
    }

    /// The derivation version each source's stored rows were last re-derived
    /// under, so "is the fix in force" is a query: `(source, version)`.
    pub fn derivation_versions(&self) -> Result<Vec<(String, u32)>> {
        let mut out = Vec::new();
        for (source, _) in DERIVATIONS {
            if let Some(v) = self.sync_state(&derivation_key(source))? {
                out.push((source.to_string(), v.parse().unwrap_or(0)));
            }
        }
        Ok(out)
    }

    pub fn reapply_landed_at(
        &mut self,
        raw_root: &std::path::Path,
        source: &str,
        derivation: u32,
    ) -> Result<usize> {
        let mut newest: BTreeMap<String, Provenance> = BTreeMap::new();
        let Ok(days) = std::fs::read_dir(raw_root.join(source)) else {
            return Ok(0);
        };
        for day in days {
            for f in std::fs::read_dir(day?.path())? {
                let path = f?.path();
                if !path.to_string_lossy().ends_with(".meta.json") {
                    continue;
                }
                let prov: Provenance = serde_json::from_slice(&std::fs::read(&path)?)?;
                let later = newest
                    .get(&prov.url)
                    .is_none_or(|o| o.fetched_at < prov.fetched_at);
                if later {
                    newest.insert(prov.url.clone(), prov);
                }
            }
        }
        let mut n = 0;
        for prov in newest.into_values() {
            let seen = self
                .conn
                .prepare("SELECT 1 FROM applied_payloads WHERE payload_hash = ?1")?
                .exists([prov.applied_key_at(derivation)])?;
            if seen {
                continue;
            }
            let day = &prov.fetched_at[..10.min(prov.fetched_at.len())];
            let path = raw_root
                .join(source)
                .join(day)
                .join(format!("{}.json", prov.sha256));
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            apply_at(self, &bytes, &prov, derivation)?;
            n += 1;
        }
        Ok(n)
    }

    /// Join again when the join itself changed since the catalog was last joined.
    /// A join otherwise runs only when a payload applies, so a deploy that
    /// changed it on a day nothing upstream changed left every printing it
    /// would now reach unlinked and unpriced until upstream next moved
    /// (sp-ogwa3i). The day-keyed payloads are forgotten as applied and the
    /// fetch marker cleared, so this sync fetches them again and prices the
    /// newly linked printings. Returns whether it re-joined.
    pub fn rejoin_if_stale(&mut self) -> Result<bool> {
        let rev = crosswalk_rev();
        if self.sync_state(KEY_CROSSWALK_REV)?.as_deref() == Some(rev.as_str()) {
            return Ok(false);
        }
        let tx = self.conn.transaction()?;
        let mut r = ApplyReport::default();
        rejoin(&tx, &mut r)?;
        // Every payload that describes a day (they are applied idempotently).
        tx.execute(
            "DELETE FROM applied_payloads WHERE instr(payload_hash, '@') > 0",
            [],
        )?;
        tx.execute(
            "DELETE FROM sync_state WHERE key = ?1",
            [swu::KEY_TCGCSV_LAST_UPDATED],
        )?;
        tx.execute(
            "INSERT INTO sync_state (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![KEY_CROSSWALK_REV, rev],
        )?;
        tx.commit()?;
        Ok(true)
    }
}

/// A foil printing is shown from its Normal scan: the shimmer is drawn over it,
/// so a foil scan is never wanted (Ryan, 2026-10-17). The Normal sibling is the
/// same set, number and variant. A foil with no Normal at its number keeps the
/// scan its source gives it (the weekly play Hyperspace foils, `LAWP` 21-40,
/// have art of their own; sp-u6tc6b), and takes the same card's Normal scan from
/// another printing, Standard first, only when the source gave it none.
fn prefer_normal_images(tx: &Transaction) -> Result<usize> {
    let mut n = tx.execute(
        "UPDATE printings SET image_url = (
           SELECT n.image_url FROM printings n
            WHERE n.set_code = printings.set_code AND n.number = printings.number
              AND n.variant = printings.variant AND n.finish = 'Normal'
              AND n.image_url IS NOT NULL
            ORDER BY n.variant_code, n.printing_id LIMIT 1)
         WHERE finish = 'Foil' AND EXISTS (
           SELECT 1 FROM printings n
            WHERE n.set_code = printings.set_code AND n.number = printings.number
              AND n.variant = printings.variant AND n.finish = 'Normal'
              AND n.image_url IS NOT NULL
              AND n.image_url IS NOT printings.image_url)",
        [],
    )?;
    n += tx.execute(
        "UPDATE printings SET image_url = (
           SELECT n.image_url FROM printings n
            WHERE n.card_id = printings.card_id AND n.finish = 'Normal'
              AND n.image_url IS NOT NULL
            ORDER BY n.variant = 'Standard' DESC, n.set_code, n.number, n.printing_id LIMIT 1)
         WHERE finish = 'Foil' AND image_url IS NULL
           AND NOT EXISTS (
             SELECT 1 FROM printings n
              WHERE n.set_code = printings.set_code AND n.number = printings.number
                AND n.variant = printings.variant AND n.finish = 'Normal'
                AND n.image_url IS NOT NULL)
           AND EXISTS (
             SELECT 1 FROM printings n
              WHERE n.card_id = printings.card_id AND n.finish = 'Normal'
                AND n.image_url IS NOT NULL
                AND n.image_url IS NOT printings.image_url)",
        [],
    )?;
    Ok(n)
}

/// Re-run the official <-> tcgcsv join over everything stored, so that a change
/// on either side re-joins the other. A catalog with no tcgcsv products stored
/// (the fake, or before the first price sync) is left exactly as it is.
fn rejoin(tx: &Transaction, r: &mut ApplyReport) -> Result<()> {
    stamp_release_dates(tx, r)?;
    let products: Vec<tcgcsv::ProductRecord> = tx
        .prepare(
            "SELECT product_id, group_id, name, number FROM tcgcsv_products ORDER BY product_id",
        )?
        .query_map([], |row| {
            Ok(tcgcsv::ProductRecord {
                product_id: row.get(0)?,
                group_id: row.get(1)?,
                name: row.get(2)?,
                number: row.get(3)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    if products.is_empty() {
        return Ok(());
    }
    let set_codes: BTreeSet<String> = tx
        .prepare("SELECT set_code FROM sets")?
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let rows: Vec<(i64, String, Option<String>)> = tx
        .prepare("SELECT group_id, name, abbreviation FROM tcgcsv_groups")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let group_names: BTreeMap<i64, String> = rows.iter().map(|(i, n, _)| (*i, n.clone())).collect();
    let groups = tcgcsv::group_infos(&rows, &set_codes);
    rehome(tx, &products, &groups, r)?;
    let printings: Vec<OfficialPrinting> = tx
        .prepare(
            "SELECT p.printing_id, p.set_code, p.number, p.variant, p.variant_code, p.finish, c.name, c.subtitle
             FROM printings p JOIN cards c ON c.card_id = p.card_id ORDER BY p.printing_id",
        )?
        .query_map([], |row| {
            Ok(OfficialPrinting {
                printing_id: row.get(0)?,
                set_code: row.get(1)?,
                number: row.get(2)?,
                variant: row.get(3)?,
                variant_code: row.get(4)?,
                finish: row.get(5)?,
                name: row.get(6)?,
                subtitle: row.get(7)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    let mut extra = crosswalk::Extra {
        remedial: &crosswalk::remedial_table(),
        ..Default::default()
    };
    for (product, sub_type) in tx
        .prepare("SELECT product_id, sub_type_name FROM tcgcsv_sub_types")?
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?
    {
        extra.sub_types.entry(product).or_default().push(sub_type);
    }
    let joined = crosswalk::join_with(&printings, &products, &groups, &group_names, &extra);
    r.token_backs = joined.token_backs;

    let want: BTreeSet<(String, String, String)> = joined
        .links
        .iter()
        .map(|l| {
            (
                l.product_id.to_string(),
                l.sub_type_name.clone(),
                l.printing_id.clone(),
            )
        })
        .collect();
    let have: Vec<(String, String, String)> = tx
        .prepare("SELECT source_id, sub_type_name, printing_id FROM printing_source_id WHERE source = 'tcgcsv'")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    for row in have.iter().filter(|h| !want.contains(*h)) {
        r.crosswalk += tx.execute(
            "DELETE FROM printing_source_id WHERE source='tcgcsv' AND source_id=?1 AND sub_type_name=?2 AND printing_id=?3",
            params![row.0, row.1, row.2],
        )?;
    }
    for l in &joined.links {
        r.crosswalk += tx.execute(
            "INSERT INTO printing_source_id (source, source_id, sub_type_name, printing_id)
             VALUES ('tcgcsv', ?1, ?2, ?3)
             ON CONFLICT(source, source_id, sub_type_name) DO UPDATE SET printing_id=excluded.printing_id
             WHERE printing_id IS NOT excluded.printing_id",
            params![l.product_id.to_string(), l.sub_type_name, l.printing_id],
        )?;
    }
    r.alarms += put_alarms(tx, &joined.alarms, JOIN_KINDS)?;
    r.alarms += tx.execute(
        "DELETE FROM alarms WHERE kind = 'unmatched_price' AND EXISTS (
           SELECT 1 FROM printing_source_id s WHERE s.source = 'tcgcsv'
             AND s.source_id || ':' || s.sub_type_name = alarms.key)",
        [],
    )?;
    Ok(())
}
