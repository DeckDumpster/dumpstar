//! The official site's public card list (`card-database/cards`) read into the
//! same catalog the old API built, over a trimmed capture of it.

#[macro_use]
extern crate spira_test_id;

use std::io::Read;
use std::path::Path;

use dumpstar_swu::apply::apply;
use dumpstar_swu::fetch::Fetch;
use dumpstar_swu::landing::{Provenance, sha256_hex};
use dumpstar_swu::record::{CardRecord, CatalogPayload, PrintingRecord};
use dumpstar_swu::swu::{OfficialRoute, OfficialSource};
use dumpstar_swu::{Catalog, CatalogSource, official};
use rusqlite::Connection;
use serde_json::{Value, json};

const KRENNIC: &str = "8560666697";
const RESILIENT: &str = "9059202647";

fn read(rel: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/swu")
        .join(rel);
    let bytes = std::fs::read(path).unwrap();
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(&bytes[..])
        .read_to_end(&mut out)
        .unwrap();
    out
}

fn card_list() -> Value {
    serde_json::from_slice(&read("card-list-trim.json.gz")).unwrap()
}

fn parse(page: &Value) -> CatalogPayload {
    official::parse_page(&serde_json::to_vec(page).unwrap())
        .unwrap()
        .payload
}

/// The record of the list `pick` names.
fn record(page: &mut Value, pick: impl Fn(&Value) -> bool) -> &mut Value {
    let group = ["leaders", "bases", "other"]
        .into_iter()
        .find(|g| page[g]["docs"].as_array().unwrap().iter().any(&pick))
        .expect("no such record");
    page[group]["docs"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|d| pick(d))
        .unwrap()
}

fn in_set(set: &'static str) -> impl Fn(&Value) -> bool {
    move |d| d["set"]["code"] == set
}

fn printing<'a>(p: &'a CatalogPayload, id: &str) -> (&'a PrintingRecord, &'a CardRecord) {
    let pr = p.printings.iter().find(|x| x.printing_id == id).unwrap();
    let card = p.cards.iter().find(|c| c.card_id == pr.card_id).unwrap();
    (pr, card)
}

struct Env {
    _dir: tempfile::TempDir,
    catalog: Catalog,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let catalog = Catalog::open_writer(&dir.path().join("shared.sqlite")).unwrap();
    Env { _dir: dir, catalog }
}

impl Env {
    fn try_apply(&mut self, bytes: &[u8]) -> dumpstar_swu::Result<()> {
        let prov = Provenance {
            source: "official".into(),
            url: "https://official.test/page".into(),
            fetched_at: "2026-12-30T06:00:00Z".into(),
            sha256: sha256_hex(bytes),
            bytes: bytes.len() as u64,
            as_of: None,
        };
        apply(&mut self.catalog, bytes, &prov).map(|_| ())
    }

    fn apply(&mut self, page: &Value) {
        self.try_apply(&serde_json::to_vec(page).unwrap()).unwrap();
    }

    fn conn(&self) -> &Connection {
        self.catalog.conn()
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        let mut s = self.conn().prepare(sql).unwrap();
        s.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn ids(&self) -> Vec<String> {
        self.rows(
            "SELECT printing_id || ' ' || card_id || ' ' || set_code || ' ' || number || ' ' || \
                    variant || ' ' || variant_code || ' ' || finish
               FROM printings ORDER BY printing_id",
        )
    }
}

/// The state of a catalog whose page was applied by a build with another
/// `set-categories.csv`: the page is remembered, its sets have no category.
#[test_id(tzoqc5l)]
#[test]
fn a_changed_remedial_file_reaches_a_page_already_applied() {
    let mut e = env();
    let page = card_list();
    e.apply(&page);
    let categories =
        "SELECT set_code || ' ' || coalesce(category, '-') FROM sets ORDER BY set_code";
    let filed = e.rows(categories);
    e.conn()
        .execute_batch(
            "UPDATE applied_payloads SET payload_hash =
               substr(payload_hash, 1, instr(payload_hash, '#r') - 1)
               WHERE instr(payload_hash, '#r') > 0;
             UPDATE sets SET category = NULL;
             INSERT INTO alarms (kind, key, severity, detail)
               SELECT 'unmapped_set_category', set_code, 'alarm', 'x' FROM sets;",
        )
        .unwrap();
    e.apply(&page);
    assert_eq!(e.rows(categories), filed);
    assert_eq!(
        e.rows("SELECT key FROM alarms WHERE kind = 'unmapped_set_category'"),
        Vec::<String>::new()
    );

    e.conn()
        .execute("UPDATE sets SET category = NULL", [])
        .unwrap();
    e.apply(&page);
    assert!(
        e.rows(categories).iter().all(|r| r.ends_with(" -")),
        "an unchanged page under unchanged files is skipped"
    );
}

#[test_id(tur1bdb)]
#[test]
fn a_card_reads_from_the_list_as_it_did_from_the_old_api() {
    let listed = parse(&card_list());
    let old = official::parse_page(&read("off-cards-p2.json.gz"))
        .unwrap()
        .payload;
    for uid in ["2579145458", "6088773439"] {
        let ((a, b), (c, d)) = (printing(&old, uid), printing(&listed, uid));
        assert_eq!(
            (
                &a.card_id,
                &a.set_code,
                &a.number,
                &a.variant,
                &a.variant_code,
                &a.finish
            ),
            (
                &c.card_id,
                &c.set_code,
                &c.number,
                &c.variant,
                &c.variant_code,
                &c.finish
            ),
        );
        assert_eq!(
            (
                &b.name,
                &b.subtitle,
                &b.card_type,
                b.cost,
                b.power,
                b.hp,
                b.unique
            ),
            (
                &d.name,
                &d.subtitle,
                &d.card_type,
                d.cost,
                d.power,
                d.hp,
                d.unique
            ),
        );
        assert_eq!(b.rules_text, d.rules_text);
        assert_eq!(b.epic_action, d.epic_action);
    }
    assert!(listed.alarms.is_empty(), "{:?}", listed.alarms);
}

#[test_id(tpdu5m5)]
#[test]
fn the_unique_icon_reads_as_unique_where_the_new_markup_draws_cunning() {
    let listed = parse(&card_list());
    let (_, card) = printing(&listed, "2614961429");
    let text = card.rules_text.as_deref().unwrap();
    assert!(text.contains("non-Unique unit"), "{text}");
    assert!(card.rules_html.as_deref().unwrap().contains("icon_unique"));
}

#[test_id(tu0lxim)]
#[test]
fn a_card_written_only_in_the_new_markup_keeps_its_icons() {
    let mut page = card_list();
    let vader = record(&mut page, |d| d["legacyUid"] == "6088773439");
    vader["card"]["abilityTextOriginalHtml"] = Value::Null;
    let listed = parse(&page);
    let (_, card) = printing(&listed, "6088773439");
    assert!(
        card.rules_text.as_deref().unwrap().starts_with(
            "Action [1 resource, exhaust]: If you played a [Villainy] card this phase"
        ),
        "{:?}",
        card.rules_text
    );
    assert!(card.rules_html.as_deref().unwrap().contains("icon_cost_1_"));
}

#[test_id(t9r7ry2)]
#[test]
fn weekly_play_is_filed_in_the_expansions_promo_set() {
    let listed = parse(&card_list());
    let wp = listed
        .printings
        .iter()
        .find(|p| p.printing_id == "1583627558")
        .unwrap();
    assert_eq!((wp.set_code.as_str(), wp.number.as_str()), ("JTLP", "1"));
    let set = listed.sets.iter().find(|s| s.set_code == "JTLP").unwrap();
    assert_eq!(set.name, "Jump to Lightspeed Promos");
}

#[test_id(t3pt6cf)]
#[test]
fn a_catalog_built_from_the_old_api_keeps_every_id() {
    let mut e = env();
    for n in 1..=10 {
        e.try_apply(&read(&format!("official-sor-pages/sor-page{n}.json.gz")))
            .unwrap();
    }
    let before = e.ids();
    e.apply(&card_list());
    let after = e.ids();
    let lost: Vec<&String> = before.iter().filter(|r| !after.contains(r)).collect();
    assert!(lost.is_empty(), "{lost:?}");
}

#[test_id(to0cz39)]
#[test]
fn what_the_list_no_longer_serves_keeps_its_stored_value() {
    let mut e = env();
    e.apply(&json!({"data": [{"id": 328, "attributes": {
        "cardUid": RESILIENT, "serialCode": "0101069", "title": "Resilient",
        "artist": "Stored Artist", "upgradePower": 0, "upgradeHp": 3,
        "expansion": {"data": {"attributes": {"code": "SOR", "name": "Spark of Rebellion"}}},
        "type": {"data": {"attributes": {"name": "Upgrade"}}},
    }}]}));
    e.apply(&card_list());
    assert_eq!(
        e.rows(&format!(
            "SELECT c.rules_text || ' / ' || p.artist FROM cards c
               JOIN printings p USING (card_id) WHERE p.printing_id = '{RESILIENT}'"
        )),
        ["Attached unit gets +0/+3. / Stored Artist"]
    );
}

#[test_id(t4w4t0v)]
#[test]
fn a_new_upgrade_has_unknown_stats_and_artist_not_zeros() {
    let mut e = env();
    e.apply(&card_list());
    assert_eq!(
        e.rows(&format!(
            "SELECT COALESCE(c.power, 'unknown') || ' ' || COALESCE(c.hp, 'unknown') || ' ' ||
                    COALESCE(p.artist, 'unknown') || ' ' || COALESCE(c.rules_text, 'unknown')
               FROM cards c JOIN printings p USING (card_id) WHERE p.printing_id = '{RESILIENT}'"
        )),
        ["unknown unknown unknown unknown"]
    );
}

#[test_id(texyolb)]
#[test]
fn an_id_once_stored_is_kept_when_the_site_later_gives_a_card_uid() {
    let mut e = env();
    let mut page = card_list();
    let list_id = record(&mut page, in_set("SKY"))["id"]
        .as_str()
        .unwrap()
        .to_string();
    e.apply(&page);
    let before = e.ids();
    assert!(before.iter().any(|r| r.starts_with(&list_id)), "{before:?}");

    record(&mut page, in_set("SKY"))["legacyUid"] = "1111111111".into();
    e.apply(&page);
    assert_eq!(e.ids(), before);
}

#[test_id(t3wy1s6)]
#[test]
fn a_printing_that_lost_its_card_uid_keeps_the_stored_id() {
    let mut e = env();
    let mut page = card_list();
    e.apply(&page);
    let before = e.ids();
    record(&mut page, |d| d["legacyUid"] == KRENNIC)["legacyUid"] = Value::Null;
    e.apply(&page);
    assert_eq!(e.ids(), before);
}

struct OnePage(Vec<u8>);

impl Fetch for OnePage {
    fn get(&self, _: &str) -> dumpstar_swu::Result<Vec<u8>> {
        Ok(self.0.clone())
    }
}

#[test_id(th993tv)]
#[test]
fn a_new_id_that_is_another_printings_card_uid_refuses_the_landing() {
    let mut page = card_list();
    record(&mut page, in_set("SKY"))["id"] = KRENNIC.into();
    let http = OnePage(serde_json::to_vec(&page).unwrap());
    let source = OfficialSource {
        http: &http,
        base: "https://official.test".into(),
        route: OfficialRoute::CardList,
        crawled_on: None,
        today: "2026-12-30".into(),
    };
    let error = source.fetch().unwrap_err().to_string();
    assert!(error.contains(KRENNIC), "{error}");

    // The same against the stored catalog, where the two are on different pages.
    let mut e = env();
    e.apply(&card_list());
    let mut alone = card_list();
    record(&mut alone, in_set("SKY"))["id"] = KRENNIC.into();
    for group in ["leaders", "bases", "other"] {
        alone[group]["docs"]
            .as_array_mut()
            .unwrap()
            .retain(|d| d["set"]["code"] == "SKY");
    }
    let error = e
        .try_apply(&serde_json::to_vec(&alone).unwrap())
        .unwrap_err()
        .to_string();
    assert!(error.contains(KRENNIC), "{error}");
}
