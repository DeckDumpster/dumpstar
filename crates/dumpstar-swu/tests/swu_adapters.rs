//! Acceptance for the official-API and tcgcsv adapters (design row S7), built on
//! the recorded payloads in `fixtures/swu/`.

#[macro_use]
extern crate spira_test_id;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeZone, Utc};
use dumpstar_swu::fetch::Fetch;
use dumpstar_swu::job::{JobReport, run_once};
use dumpstar_swu::swu::{OfficialRoute, OfficialSource, TcgcsvSource};
use dumpstar_swu::{Catalog, check, official};
use rusqlite::Connection;
use serde_json::{Value, json};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/swu")
}

fn read(rel: &str) -> Vec<u8> {
    let bytes = std::fs::read(fixtures().join(rel)).unwrap();
    if rel.ends_with(".gz") {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(&bytes[..])
            .read_to_end(&mut out)
            .unwrap();
        out
    } else {
        bytes
    }
}

/// One official entry with the keyword relation and the text the importer
/// reads the keyword numbers from.
fn keyword_page(keywords: &[&str], text: &str, extra: Value) -> Vec<u8> {
    let kws: Vec<Value> = keywords
        .iter()
        .map(|k| json!({"id": 1, "attributes": {"name": k}}))
        .collect();
    let mut a = json!({
        "title": "Test Unit", "subtitle": null, "cardUid": "9001", "cardNumber": 1,
        "serialCode": "0101001", "cardId": "kw-1", "text": text,
        "expansion": {"data": {"attributes": {"code": "SOR", "name": "Spark of Rebellion", "sortValue": 1}}},
        "variantTypes": {"data": [{"attributes": {"name": "Standard", "foil": false}}]},
        "rarity": {"data": {"attributes": {"name": "Common"}}},
        "type": {"data": {"attributes": {"name": "Unit"}}},
        "keywords": {"data": kws}
    });
    for (k, v) in extra.as_object().unwrap() {
        a[k] = v.clone();
    }
    serde_json::to_vec(
        &json!({"data": [{"id": 1, "attributes": a}], "meta": {"pagination": {"pageCount": 1}}}),
    )
    .unwrap()
}

#[test_id(t4v04yx)]
#[test]
fn every_known_keyword_parses_with_its_number() {
    let all: Vec<&str> = official::KNOWN_KEYWORDS.to_vec();
    let text = "Raid 2\nRestore 1, Exploit 3\nSentinel\nSmuggle [2 resources]\nPiloting [Rebel]\nBounty - x";
    let page = official::parse_page(&keyword_page(
        &all,
        text,
        json!({"unique": true, "epicAction": "Epic Action: Deal 4 damage."}),
    ))
    .unwrap();
    assert!(page.payload.alarms.is_empty(), "{:?}", page.payload.alarms);
    let c = &page.payload.cards[0];
    assert_eq!(c.keywords.len(), all.len());
    let val = |n: &str| c.keywords.iter().find(|k| k.name == n).unwrap().value;
    assert_eq!(val("Raid"), Some(2));
    assert_eq!(val("Restore"), Some(1));
    assert_eq!(val("Exploit"), Some(3));
    assert_eq!(val("Sentinel"), None);
    assert!(c.unique);
    assert_eq!(
        c.epic_action.as_deref(),
        Some("Epic Action: Deal 4 damage.")
    );
}

#[test_id(t7t3k4j)]
#[test]
fn support_and_plot_are_derived_as_keywords() {
    for (kw, title) in [
        ("Support", "Honorable Nite Owl"),
        ("Plot", "Lurking Snub Fighter"),
    ] {
        let page = official::parse_page(&keyword_page(
            &[kw],
            &format!("{kw}\nWhen Played: draw a card."),
            json!({"title": title}),
        ))
        .unwrap();
        assert!(page.payload.alarms.is_empty(), "{:?}", page.payload.alarms);
        let c = &page.payload.cards[0];
        assert_eq!(c.keywords.len(), 1, "{kw}");
        assert_eq!(c.keywords[0].name, kw);
        assert!(!c.keywords[0].granted);
    }
}

#[test_id(t3d4dai)]
#[test]
fn a_base_with_its_epic_action_in_text_has_epic_action_populated() {
    let text = "Epic Action: Give a Shield token to a non-leader unit.";
    let page = official::parse_page(&keyword_page(
        &[],
        text,
        json!({"title": "Security Complex", "hp": 25, "epicAction": null,
               "type": {"data": {"attributes": {"name": "Base"}}}}),
    ))
    .unwrap();
    assert_eq!(page.payload.cards[0].epic_action.as_deref(), Some(text));
    let page = official::parse_page(&keyword_page(&[], "Raid 2", json!({}))).unwrap();
    assert_eq!(page.payload.cards[0].epic_action, None);
}

#[test_id(tmeb1ne)]
#[test]
fn an_unparseable_keyword_is_an_alarm_not_silence() {
    let page =
        official::parse_page(&keyword_page(&["Frobnicate"], "Frobnicate", json!({}))).unwrap();
    assert_eq!(page.payload.alarms[0].kind, "official_unparseable_keyword");
    let page = official::parse_page(&keyword_page(&["Raid"], "Raid", json!({}))).unwrap();
    assert_eq!(page.payload.alarms[0].kind, "official_unparseable_keyword");
    assert!(!page.payload.cards[0].unique);
}

#[test_id(tgdvxgr)]
#[test]
fn keywords_survive_apply() {
    let raw = keyword_page(&["Raid"], "Raid 2", json!({"unique": true}));
    let dir = tempfile::tempdir().unwrap();
    let mut cat = Catalog::open_writer(&dir.path().join("c.sqlite")).unwrap();
    let bytes = raw;
    let prov = dumpstar_swu::landing::Provenance {
        source: "official".into(),
        url: "test://keywords".into(),
        fetched_at: at(1, 0).to_rfc3339(),
        sha256: "kw".into(),
        bytes: 0,
        as_of: None,
    };
    dumpstar_swu::apply::apply(&mut cat, &bytes, &prov).unwrap();
    let (kw, uniq): (String, bool) = cat
        .conn()
        .query_row("SELECT keywords, is_unique FROM cards", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(kw, r#"[{"name":"Raid","value":2}]"#);
    assert!(uniq);
}

fn at(day: u32, hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, day, hour, 0, 0).unwrap()
}

/// Serves recorded bytes by URL and remembers what it was asked for.
struct Recorded {
    official_pages: Vec<Vec<u8>>,
    last_updated: String,
    groups: Vec<u8>,
    products: BTreeMap<i64, Vec<u8>>,
    prices: BTreeMap<i64, Vec<u8>>,
    asked: RefCell<Vec<String>>,
}

impl Fetch for Recorded {
    fn get(&self, url: &str) -> dumpstar_swu::Result<Vec<u8>> {
        self.asked.borrow_mut().push(url.to_string());
        if let Some(rest) = url.split("pagination[page]=").nth(1) {
            let n: usize = rest.split('&').next().unwrap().parse().unwrap();
            return Ok(self.official_pages[n - 1].clone());
        }
        if url.ends_with("last-updated.txt") {
            return Ok(self.last_updated.clone().into_bytes());
        }
        if url.ends_with("/groups") {
            return Ok(self.groups.clone());
        }
        let parts: Vec<&str> = url.rsplit('/').take(2).collect();
        let gid: i64 = parts[1].parse().unwrap();
        let map = if parts[0] == "products" {
            &self.products
        } else {
            &self.prices
        };
        Ok(map
            .get(&gid)
            .cloned()
            .unwrap_or_else(|| br#"{"success":true,"results":[]}"#.to_vec()))
    }
}

fn sor() -> Recorded {
    let mut products = BTreeMap::new();
    let mut prices = BTreeMap::new();
    products.insert(23405, read("sor-products.json.gz"));
    prices.insert(23405, read("sor-prices.json"));
    products.insert(23451, read("sor-wpp-products.json"));
    prices.insert(23451, read("sor-wpp-prices.json"));
    for g in [23452, 23453, 23454, 23455] {
        products.insert(g, read(&format!("promo-{g}-products.json.gz")));
        prices.insert(g, read(&format!("promo-{g}-prices.json.gz")));
    }
    Recorded {
        official_pages: (1..=10)
            .map(|i| read(&format!("official-sor-pages/sor-page{i}.json.gz")))
            .collect(),
        last_updated: String::from_utf8(read("last-updated.txt")).unwrap(),
        groups: read("swu-groups.json"),
        products,
        prices,
        asked: RefCell::new(vec![]),
    }
}

struct Env {
    _dir: tempfile::TempDir,
    raw: PathBuf,
    db: PathBuf,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    Env {
        raw: dir.path().join("raw"),
        db: dir.path().join("shared.sqlite"),
        _dir: dir,
    }
}

fn state(e: &Env, key: &str) -> Option<String> {
    Catalog::open_writer(&e.db)
        .unwrap()
        .sync_state(key)
        .unwrap()
}

fn day_of(now: DateTime<Utc>) -> String {
    now.format("%Y-%m-%d").to_string()
}

fn sync_official(e: &Env, http: &dyn Fetch, now: DateTime<Utc>) -> Vec<JobReport> {
    let src = OfficialSource {
        http,
        base: "https://official.test".into(),
        route: OfficialRoute::Legacy,
        crawled_on: state(e, "official.crawled_on"),
        today: day_of(now),
    };
    run_once(&src, &e.raw, &e.db, now).unwrap()
}

fn sync_tcgcsv(e: &Env, http: &dyn Fetch, now: DateTime<Utc>) -> Vec<JobReport> {
    let src = TcgcsvSource {
        http,
        base: "https://tcgcsv.test".into(),
        last_updated: state(e, "tcgcsv.last_updated"),
    };
    run_once(&src, &e.raw, &e.db, now).unwrap()
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn alarms(conn: &Connection, kind: &str) -> Vec<String> {
    let mut s = conn
        .prepare("SELECT key FROM alarms WHERE kind = ?1 ORDER BY key")
        .unwrap();
    s.query_map([kind], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

fn uid_of(conn: &Connection, set: &str, number: &str, variant: &str, finish: &str) -> String {
    conn.query_row(
        "SELECT printing_id FROM printings WHERE set_code=?1 AND number=?2 AND variant=?3 AND finish=?4",
        [set, number, variant, finish],
        |r| r.get(0),
    )
    .unwrap()
}

fn priced(conn: &Connection, printing: &str, day: &str) -> bool {
    count(
        conn,
        &format!(
            "SELECT COUNT(*) FROM prices WHERE printing_id='{printing}' AND source='tcgcsv' AND observed_on='{day}'"
        ),
    ) == 1
}

fn all_ids(conn: &Connection) -> BTreeSet<String> {
    let mut s = conn.prepare("SELECT printing_id FROM printings").unwrap();
    s.query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

// ---- parsers on the recorded payloads -------------------------------------

#[test_id(twpg5on)]
#[test]
fn the_single_card_fetch_parses_to_one_hyperspace_printing() {
    let page = official::parse_page(&read("off-single-uid.json")).unwrap();
    let p = &page.payload.printings[0];
    assert_eq!(p.printing_id, "6202608327");
    assert_eq!((p.set_code.as_str(), p.number.as_str()), ("SOR", "1"));
    assert_eq!(
        (p.variant.as_str(), p.finish.as_str()),
        ("Hyperspace", "Normal")
    );
    assert_eq!(p.official_card_uid.as_deref(), Some("6202608327"));
    let c = &page.payload.cards[0];
    assert_eq!(c.card_id, "2579145458");
    assert_eq!(
        (c.name.as_str(), c.subtitle.as_deref()),
        ("Luke Skywalker", Some("Faithful Friend"))
    );
    assert_eq!((c.cost, c.power, c.hp), (Some(6), Some(4), Some(7)));
    assert!(c.rules_text.as_deref().unwrap().contains("Shield token"));
    assert!(page.max_updated_at.is_some());
}

#[test_id(t5d5n8j)]
#[test]
fn anakin_tempted_by_the_dark_side_has_no_color_in_the_official_record() {
    let page = official::parse_page(&read("off-lof-18.json.gz")).unwrap();
    let c = &page.payload.cards[0];
    assert_eq!(
        (
            c.name.as_str(),
            c.subtitle.as_deref(),
            c.card_type.as_deref()
        ),
        (
            "Anakin Skywalker",
            Some("Tempted by the Dark Side"),
            Some("Leader")
        )
    );
    assert_eq!(c.aspects, ["Heroism"]);
}

#[test_id(tjzkrsb)]
#[test]
fn the_bulk_page_parses_both_entries_and_reports_the_page_count() {
    let page = official::parse_page(&read("off-cards-p2.json.gz")).unwrap();
    assert_eq!(page.payload.printings.len(), 2);
    assert_eq!(page.page_count, 5097);
    assert!(page.payload.alarms.is_empty());
}

#[test_id(teaj2ez)]
#[test]
fn a_malformed_official_entry_is_an_alarm_not_a_dropped_row() {
    let bytes = serde_json::to_vec(&json!({"data": [{"id": 7, "attributes": {"title": "x"}}],
        "meta": {"pagination": {"pageCount": 1}}}))
    .unwrap();
    let page = official::parse_page(&bytes).unwrap();
    assert!(page.payload.printings.is_empty());
    assert_eq!(page.payload.alarms[0].kind, "official_bad_record");
}

// ---- the load --------------------------------------------------------------

#[test_id(thuon8y)]
#[test]
fn a_full_sor_load_has_every_official_printing_and_keeps_ids_across_a_second_load() {
    let e = env();
    let http = sor();
    sync_official(&e, &http, at(13, 4));
    let conn = Catalog::open_readonly(&e.db).unwrap();
    assert_eq!(count(conn.conn(), "SELECT COUNT(*) FROM printings"), 991);
    let before = all_ids(conn.conn());
    drop(conn);

    // The same catalog, re-serialised (a new hash), on a later day, and one
    // card's rarity changed upstream.
    let mut pages: Vec<Vec<u8>> = http
        .official_pages
        .iter()
        .map(|p| serde_json::to_vec_pretty(&serde_json::from_slice::<Value>(p).unwrap()).unwrap())
        .collect();
    let mut first: Value = serde_json::from_slice(&pages[0]).unwrap();
    first["data"][0]["attributes"]["rarity"]["data"]["attributes"]["name"] = json!("Mythic");
    pages[0] = serde_json::to_vec_pretty(&first).unwrap();
    let again = Recorded {
        official_pages: pages,
        ..sor()
    };
    let r = sync_official(&e, &again, at(14, 4));
    assert!(
        r.iter().any(|j| j.applied.printings == 1),
        "only the edited printing is written"
    );
    let conn = Catalog::open_readonly(&e.db).unwrap();
    assert_eq!(
        all_ids(conn.conn()),
        before,
        "every printing keeps its printing_id"
    );
    assert_eq!(count(conn.conn(), "SELECT COUNT(*) FROM printings"), 991);
}

/// A 102-page crawl of 10,193 entries, as the real API serves it, built from the
/// recorded SOR entries so the shape is real and the count is the acceptance's.
fn synthetic_pages(total: usize) -> Vec<Vec<u8>> {
    let sor: Vec<Value> = (1..=10)
        .flat_map(|i| {
            let v: Value =
                serde_json::from_slice(&read(&format!("official-sor-pages/sor-page{i}.json.gz")))
                    .unwrap();
            v["data"].as_array().unwrap().clone()
        })
        .collect();
    let slim: Vec<Value> = sor
        .iter()
        .map(|e| {
            let a = &e["attributes"];
            let mut o = json!({});
            for k in [
                "title",
                "subtitle",
                "cardNumber",
                "serialCode",
                "hyperspace",
                "showcase",
                "cardId",
                "expansion",
                "variantTypes",
                "rarity",
            ] {
                o[k] = a[k].clone();
            }
            o
        })
        .collect();
    let pages = total.div_ceil(100);
    (0..pages)
        .map(|p| {
            let data: Vec<Value> = (p * 100..((p + 1) * 100).min(total))
                .map(|i| {
                    let mut a = slim[i % slim.len()].clone();
                    let block = i / slim.len();
                    let serial = a["serialCode"].as_str().unwrap().to_string();
                    a["serialCode"] = json!(format!("{:02}{}", block, &serial[2..]));
                    a["cardUid"] = json!(format!("{}", 1_000_000_000 + i));
                    a["updatedAt"] = json!(format!("2026-09-{:02}T10:00:00.000Z", 1 + i % 28));
                    a["expansion"]["data"]["attributes"]["code"] = json!(format!("X{block:02}"));
                    json!({"id": i + 1, "attributes": a})
                })
                .collect();
            serde_json::to_vec(&json!({"data": data, "meta": {"pagination": {"page": p + 1, "pageSize": 100, "pageCount": pages, "total": total}}})).unwrap()
        })
        .collect()
}

#[test_id(thbfxpn)]
#[test]
fn a_full_crawl_is_10193_printings_and_every_one_keeps_its_id_on_a_second_load() {
    let e = env();
    let mut http = sor();
    http.official_pages = synthetic_pages(10_193);
    assert_eq!(http.official_pages.len(), 102);
    sync_official(&e, &http, at(13, 4));
    let before = {
        let c = Catalog::open_readonly(&e.db).unwrap();
        assert_eq!(count(c.conn(), "SELECT COUNT(*) FROM printings"), 10_193);
        all_ids(c.conn())
    };
    assert_eq!(before.len(), 10_193);
    assert_eq!(http.asked.borrow().len(), 102);

    // Next day: the same catalog, re-serialised, changes nothing.
    http.official_pages = http
        .official_pages
        .iter()
        .map(|p| serde_json::to_vec_pretty(&serde_json::from_slice::<Value>(p).unwrap()).unwrap())
        .collect();
    let second = sync_official(&e, &http, at(14, 4));
    for j in &second {
        let a = &j.applied;
        assert_eq!(
            a.sets + a.cards + a.printings + a.crosswalk + a.alarms,
            0,
            "{a:?}"
        );
    }
    let c = Catalog::open_readonly(&e.db).unwrap();
    assert_eq!(all_ids(c.conn()), before);
}

#[test_id(tbf9w6g)]
#[test]
fn at_most_one_official_crawl_a_day() {
    let e = env();
    let http = sor();
    sync_official(&e, &http, at(13, 4));
    let n = http.asked.borrow().len();
    assert_eq!(n, 10);
    let r = sync_official(&e, &http, at(13, 16));
    assert!(r.is_empty());
    assert_eq!(http.asked.borrow().len(), n, "no request on the same day");
}

#[test_id(tsfejsa)]
#[test]
fn the_official_urls_are_the_public_card_list() {
    let http = sor();
    let src = OfficialSource {
        http: &http,
        base: dumpstar_swu::swu::OFFICIAL_BASE.into(),
        route: OfficialRoute::CardList,
        crawled_on: None,
        today: "2026-10-13".into(),
    };
    assert_eq!(
        src.page_url(3),
        "https://back.starwarsunlimited.com/api/card-database/cards?locale=en\
         &filters%5BprintingType%5D=all&sort=id&limit=500&page=3"
    );
    assert!(dumpstar_swu::fetch::USER_AGENT.contains("dumpstar"));
}

// ---- prices and the join ---------------------------------------------------

fn loaded() -> (Env, Recorded) {
    let e = env();
    let http = sor();
    sync_official(&e, &http, at(13, 4));
    sync_tcgcsv(&e, &http, at(13, 4));
    (e, http)
}

#[test_id(tqlo5dx)]
#[test]
fn at_least_99_percent_of_non_token_printings_get_a_price_row() {
    let (e, _) = loaded();
    let c = Catalog::open_readonly(&e.db).unwrap();
    let non_token = "p.number NOT GLOB '[Tt][0-9]*'";
    let total = count(
        c.conn(),
        &format!("SELECT COUNT(*) FROM printings p WHERE {non_token}"),
    );
    let with = count(
        c.conn(),
        &format!(
            "SELECT COUNT(*) FROM printings p WHERE {non_token} AND EXISTS
               (SELECT 1 FROM prices x WHERE x.printing_id = p.printing_id AND x.observed_on = '2026-10-12')"
        ),
    );
    assert_eq!(total, 987);
    assert!(
        with as f64 / total as f64 >= 0.99,
        "{with} of {total} printings priced"
    );
    let cov = check::coverage(c.conn(), "2026-10-12").unwrap();
    assert!(cov.ratio() >= 0.99, "{cov:?}");
}

#[test_id(tb2uxaa)]
#[test]
fn official_identity_wins_and_tcgcsv_only_supplies_ids_and_prices() {
    let (e, _) = loaded();
    let c = Catalog::open_readonly(&e.db).unwrap();
    // Takedown: official number 77; tcgcsv Number 077/252, one product for both finishes.
    let normal = uid_of(c.conn(), "SOR", "77", "Standard", "Normal");
    let foil = uid_of(c.conn(), "SOR", "77", "Standard", "Foil");
    assert_ne!(normal, foil);
    let pid = |p: &str, sub: &str| -> Option<String> {
        c.conn()
            .query_row(
                "SELECT source_id FROM printing_source_id WHERE source='tcgcsv' AND printing_id=?1 AND sub_type_name=?2",
                [p, sub],
                |r| r.get(0),
            )
            .ok()
    };
    assert_eq!(pid(&normal, "Normal").as_deref(), Some("540198"));
    assert_eq!(pid(&foil, "Foil").as_deref(), Some("540198"));
    assert!(priced(c.conn(), &normal, "2026-10-12") && priced(c.conn(), &foil, "2026-10-12"));
    // The Hyperspace Luke is listed by tcgcsv in the Event Exclusive Promos
    // group, and filed there: in SORP, not at the number of Director Krennic.
    let hs = uid_of(c.conn(), "SORP", "1", "Event Exclusive", "Normal");
    assert_eq!(pid(&hs, "Normal").as_deref(), Some("542170"));
    assert!(priced(c.conn(), &hs, "2026-10-12"));
    // Weekly Play promos join through the hand-kept group table.
    let wp = uid_of(c.conn(), "SORP", "20", "Weekly Play", "Normal");
    assert!(priced(c.conn(), &wp, "2026-10-12"));
    assert_eq!(
        count(
            c.conn(),
            "SELECT COUNT(*) FROM cards WHERE name = 'Luke Skywalker'"
        ),
        2
    );
}

#[test_id(tmgsq34)]
#[test]
fn weekly_play_and_event_exclusive_printings_are_filed_by_their_tcgplayer_group() {
    let (e, _) = loaded();
    let c = Catalog::open_readonly(&e.db).unwrap();
    // The Weekly Play run is whole in SORP; nothing of it sits in SOR.
    let nums = count(
        c.conn(),
        "SELECT COUNT(DISTINCT number) FROM printings WHERE set_code='SORP' AND variant='Weekly Play' AND CAST(number AS INTEGER) BETWEEN 1 AND 20",
    );
    assert_eq!(nums, 20);
    uid_of(c.conn(), "SORP", "4", "Weekly Play", "Normal");
    assert_eq!(
        count(
            c.conn(),
            "SELECT COUNT(*) FROM printings WHERE set_code='SOR' AND number IN ('1','2') AND variant <> 'Standard'"
        ),
        0
    );
    // SOR #1 is Director Krennic, as the binder takes it.
    let name: String = c
        .conn()
        .query_row(
            "SELECT c.name FROM printings p JOIN cards c USING (card_id) WHERE p.set_code='SOR' AND p.number='1' AND p.variant='Standard'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(name, "Director Krennic");
    assert!(alarms(c.conn(), "group_set_mismatch").is_empty());
}

#[test_id(tolmku6)]
#[test]
fn token_backs_are_handled_not_counted_as_misses() {
    let (e, _) = loaded();
    let c = Catalog::open_readonly(&e.db).unwrap();
    // 'Capital City // Shield' (20 // T02) and the like price nothing and alarm nothing.
    let alarmed: Vec<String> = [
        "official_without_tcgcsv",
        "tcgcsv_without_official",
        "unmatched_price",
    ]
    .iter()
    .flat_map(|k| alarms(c.conn(), k))
    .collect();
    for pid in 542201..=542232 {
        assert!(
            !alarmed.contains(&pid.to_string()),
            "token-back product {pid} alarmed"
        );
    }
    assert!(alarmed.iter().all(|k| !k.starts_with("542")), "{alarmed:?}");
    // The standalone token product prices the first token, and the second token
    // of the pair is a counted token back, not an alarm.
    let exp = uid_of(c.conn(), "SOR", "T01", "Standard", "Normal");
    assert!(priced(c.conn(), &exp, "2026-10-12"));
    let shield = uid_of(c.conn(), "SOR", "T02", "Standard", "Normal");
    assert!(!alarmed.contains(&shield));
    assert!(
        alarms(c.conn(), "official_unlisted")
            .iter()
            .all(|k| *k != shield)
    );
    assert_eq!(
        count(
            c.conn(),
            &format!("SELECT COUNT(*) FROM prices WHERE printing_id='{shield}'")
        ),
        0
    );
}

#[test_id(tncg6xn)]
#[test]
fn the_recorded_sor_load_raises_no_alarm_of_its_own() {
    let (e, _) = loaded();
    let c = Catalog::open_readonly(&e.db).unwrap();
    assert!(
        check::stored(c.conn()).unwrap().is_empty(),
        "{:?}",
        check::stored(c.conn()).unwrap()
    );
    let info = count(
        c.conn(),
        "SELECT COUNT(*) FROM alarms WHERE severity='info'",
    );
    assert!(info > 0, "unlisted promos are counted, not hidden");
}

#[test_id(tj6gvjj)]
#[test]
fn sealed_products_get_their_own_price_series_and_the_card_prices_are_unchanged() {
    let (e, _) = loaded();
    let c = Catalog::open_readonly(&e.db).unwrap();
    let sealed = count(
        c.conn(),
        "SELECT COUNT(*) FROM tcgcsv_products WHERE number IS NULL",
    );
    assert!(sealed > 0, "the recorded load has sealed products");
    let stored = count(c.conn(), "SELECT COUNT(*) FROM sealed_prices");
    assert!(stored > 0, "sealed price rows are stored");
    assert_eq!(
        count(
            c.conn(),
            "SELECT COUNT(*) FROM sealed_prices s
              WHERE NOT EXISTS (SELECT 1 FROM tcgcsv_products t
                                 WHERE t.product_id = s.tcgplayer_product_id AND t.number IS NULL)"
        ),
        0,
        "only numberless products land in the sealed series"
    );
    assert_eq!(
        count(
            c.conn(),
            "SELECT COUNT(*) FROM prices WHERE observed_on = '2026-10-12'"
        ),
        count(
            c.conn(),
            "SELECT COUNT(*) FROM prices p JOIN printings g USING (printing_id)
              WHERE p.observed_on = '2026-10-12'"
        ),
        "the card series holds card printings only"
    );
    let again = {
        let http = sor();
        sync_tcgcsv(&e, &http, at(13, 5));
        count(c.conn(), "SELECT COUNT(*) FROM sealed_prices")
    };
    assert_eq!(again, stored, "a second sync of the same day adds nothing");
}

/// Serves a picture per URL and refuses any URL it was not told about.
struct Pictures {
    asked: RefCell<Vec<String>>,
}

impl Fetch for Pictures {
    fn get(&self, url: &str) -> dumpstar_swu::Result<Vec<u8>> {
        self.asked.borrow_mut().push(url.to_string());
        Ok(format!("jpeg bytes of {url}").into_bytes())
    }
}

#[test_id(tsixhnp)]
#[test]
fn a_refresh_stores_each_sealed_products_picture_locally_with_its_source() {
    let (e, _) = loaded();
    let c = Catalog::open_writer(&e.db).unwrap();
    let ids: Vec<i64> = c
        .conn()
        .prepare("SELECT product_id FROM tcgcsv_products WHERE number IS NULL AND group_id = 23405 ORDER BY 1")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(ids.len(), 6, "the recorded SOR group's sealed products");
    assert_eq!(
        count(
            c.conn(),
            "SELECT COUNT(*) FROM sealed_images WHERE retrieved_on IS NULL"
        ),
        count(c.conn(), "SELECT COUNT(*) FROM sealed_images"),
        "nothing is stored until the image pass runs"
    );

    let dir = tempfile::tempdir().unwrap();
    let pics = Pictures {
        asked: RefCell::new(vec![]),
    };
    let report = dumpstar_swu::images::fetch_pending(&c, &pics, dir.path(), "2026-10-13").unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    for id in &ids {
        let file = dir.path().join(format!("{id}.jpg"));
        assert!(file.exists(), "{id} is in the store");
        let (url, on): (String, String) = c
            .conn()
            .query_row(
                "SELECT source_url, retrieved_on FROM sealed_images WHERE product_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            url,
            format!("https://tcgplayer-cdn.tcgplayer.com/product/{id}_200w.jpg")
        );
        assert_eq!(on, "2026-10-13");
    }
    assert_eq!(
        count(
            c.conn(),
            "SELECT COUNT(*) FROM sealed_images s JOIN tcgcsv_products t USING (product_id)
              WHERE t.number IS NOT NULL"
        ),
        0,
        "card products have no sealed picture"
    );

    let again = dumpstar_swu::images::fetch_pending(&c, &pics, dir.path(), "2026-10-14").unwrap();
    assert_eq!(again.stored, 0, "a stored picture is not fetched again");
    assert_eq!(pics.asked.borrow().len(), report.stored);
}

struct Forbidden;

impl Fetch for Forbidden {
    fn get(&self, url: &str) -> dumpstar_swu::Result<Vec<u8>> {
        Err(dumpstar_swu::CatalogError::Source(format!(
            "source: {url}: HTTP 403 Forbidden"
        )))
    }
}

#[test_id(tyse93f)]
#[test]
fn a_forbidden_sealed_picture_is_reported_and_alarmed_not_fatal() {
    let (e, _) = loaded();
    let c = Catalog::open_writer(&e.db).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let r = dumpstar_swu::images::fetch_pending(&c, &Forbidden, dir.path(), "2026-10-16").unwrap();
    assert!(!r.failed.is_empty());
    assert!(
        r.coverage_line().contains("403 Forbidden"),
        "{}",
        r.coverage_line()
    );
    let alarms = dumpstar_swu::check::missing_sealed_images(c.conn()).unwrap();
    assert_eq!(
        alarms.len(),
        1,
        "every picture refused crosses the threshold"
    );
}

fn edit_products(http: &mut Recorded, f: impl FnOnce(&mut Vec<Value>)) {
    let mut v: Value = serde_json::from_slice(&http.products[&23405]).unwrap();
    f(v["results"].as_array_mut().unwrap());
    http.products.insert(23405, serde_json::to_vec(&v).unwrap());
}

#[test_id(tfcwij0)]
#[test]
fn a_printing_missing_from_tcgcsv_raises_an_alarm() {
    let e = env();
    let mut http = sor();
    edit_products(&mut http, |r| r.retain(|p| p["productId"] != 540198));
    sync_official(&e, &http, at(13, 4));
    sync_tcgcsv(&e, &http, at(13, 4));
    let c = Catalog::open_readonly(&e.db).unwrap();
    let normal = uid_of(c.conn(), "SOR", "77", "Standard", "Normal");
    let foil = uid_of(c.conn(), "SOR", "77", "Standard", "Foil");
    let got = alarms(c.conn(), "official_without_tcgcsv");
    assert!(got.contains(&normal) && got.contains(&foil), "{got:?}");
    assert!(!priced(c.conn(), &normal, "2026-10-12"));
    // The orphaned price rows are an alarm too, not a silent drop.
    assert!(alarms(c.conn(), "unmatched_price").contains(&"540198:Normal".to_string()));
    assert!(!check::stored(c.conn()).unwrap().is_empty());
}

#[test_id(tu76o5s)]
#[test]
fn a_tcgcsv_product_with_no_official_printing_raises_an_alarm_and_is_never_merged() {
    let e = env();
    let mut http = sor();
    edit_products(&mut http, |r| {
        let mut ghost = r.iter().find(|p| p["productId"] == 540198).unwrap().clone();
        ghost["productId"] = json!(999_001);
        ghost["name"] = json!("Ghost Trooper");
        ghost["extendedData"] = json!([{"name": "Number", "value": "999/252"}]);
        r.push(ghost);
    });
    sync_official(&e, &http, at(13, 4));
    sync_tcgcsv(&e, &http, at(13, 4));
    let c = Catalog::open_readonly(&e.db).unwrap();
    assert_eq!(
        alarms(c.conn(), "tcgcsv_without_official"),
        vec!["999001".to_string()]
    );
    assert_eq!(
        count(
            c.conn(),
            "SELECT COUNT(*) FROM printing_source_id WHERE source_id='999001'"
        ),
        0
    );
}

#[test_id(tyeq1p9)]
#[test]
fn a_number_that_points_at_another_card_is_not_merged() {
    let e = env();
    let mut http = sor();
    edit_products(&mut http, |r| {
        let p = r.iter_mut().find(|p| p["productId"] == 540198).unwrap();
        p["name"] = json!("Obi-Wan Kenobi - Patient Mentor");
    });
    sync_official(&e, &http, at(13, 4));
    sync_tcgcsv(&e, &http, at(13, 4));
    let c = Catalog::open_readonly(&e.db).unwrap();
    let normal = uid_of(c.conn(), "SOR", "77", "Standard", "Normal");
    assert!(alarms(c.conn(), "official_without_tcgcsv").contains(&normal));
    assert!(alarms(c.conn(), "tcgcsv_without_official").contains(&"540198".to_string()));
    assert_eq!(
        count(
            c.conn(),
            "SELECT COUNT(*) FROM printing_source_id WHERE source='tcgcsv' AND source_id='540198'"
        ),
        0
    );
}

#[test_id(tvh4s9i)]
#[test]
fn a_group_that_maps_to_no_official_set_raises_an_alarm() {
    let e = env();
    let mut http = sor();
    let mut v: Value = serde_json::from_slice(&http.products[&23405]).unwrap();
    for p in v["results"].as_array_mut().unwrap() {
        p["groupId"] = json!(24812);
        p["productId"] = json!(p["productId"].as_i64().unwrap() + 1_000_000);
    }
    http.products.insert(24812, serde_json::to_vec(&v).unwrap());
    sync_official(&e, &http, at(13, 4));
    sync_tcgcsv(&e, &http, at(13, 4));
    let c = Catalog::open_readonly(&e.db).unwrap();
    assert_eq!(
        alarms(c.conn(), "unmapped_group"),
        vec!["24812".to_string()]
    );
}

#[test_id(tt6ay0c)]
#[test]
fn an_unchanged_last_updated_stamp_fetches_nothing_else() {
    let (e, http) = loaded();
    http.asked.borrow_mut().clear();
    let r = sync_tcgcsv(&e, &http, at(13, 9));
    assert!(r.is_empty());
    let asked = http.asked.borrow();
    assert_eq!(asked.len(), 1);
    assert!(asked[0].ends_with("/last-updated.txt"));
}

#[test_id(tc0nrmo)]
#[test]
fn the_tcgcsv_calls_follow_the_prescribed_order() {
    let e = env();
    let http = sor();
    sync_official(&e, &http, at(13, 4));
    http.asked.borrow_mut().clear();
    sync_tcgcsv(&e, &http, at(13, 4));
    let asked = http.asked.borrow();
    assert!(asked[0].ends_with("/last-updated.txt"));
    assert!(asked[1].ends_with("/tcgplayer/79/groups"));
    assert!(asked[2].ends_with("/products") && asked[3].ends_with("/prices"));
}

// ---- the skipped day -------------------------------------------------------

fn priced_on(e: &Env, http: &Recorded, stamp: &str, now: DateTime<Utc>) {
    let http = Recorded {
        last_updated: stamp.into(),
        official_pages: http.official_pages.clone(),
        groups: http.groups.clone(),
        products: http.products.clone(),
        prices: http.prices.clone(),
        asked: RefCell::new(vec![]),
    };
    sync_tcgcsv(e, &http, now);
}

#[test_id(tknyzsw)]
#[test]
fn a_skipped_price_day_raises_an_alarm_within_the_next_check_window() {
    let e = env();
    let http = sor();
    sync_official(&e, &http, at(10, 4));
    priced_on(&e, &http, "2026-10-10T20:05:44+0000", at(10, 21));
    priced_on(&e, &http, "2026-10-11T20:05:44+0000", at(11, 21));
    // 12 October never arrives; 13 October does.
    priced_on(&e, &http, "2026-10-13T20:05:44+0000", at(13, 21));
    let c = Catalog::open_readonly(&e.db).unwrap();
    let missing: Vec<String> = check::missing_price_days(c.conn(), at(13, 23))
        .unwrap()
        .into_iter()
        .map(|a| a.key)
        .collect();
    assert_eq!(missing, vec!["2026-10-12".to_string()]);
    assert!(
        check::run(c.conn(), at(13, 23))
            .unwrap()
            .iter()
            .any(|a| a.kind == "missing_price_day")
    );

    // The window: a day is due the morning after, once the 07:00 derive has had
    // its hour, not before.
    let c2 = env();
    sync_official(&c2, &http, at(10, 4));
    priced_on(&c2, &http, "2026-10-11T20:05:44+0000", at(11, 21));
    let r = Catalog::open_readonly(&c2.db).unwrap();
    assert!(
        check::missing_price_days(r.conn(), at(13, 7))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        check::missing_price_days(r.conn(), at(13, 8))
            .unwrap()
            .len(),
        1
    );
    // A day that did arrive, checked an hour after its derive, is quiet.
    priced_on(&c2, &http, "2026-10-12T20:05:44+0000", at(13, 7));
    let r = Catalog::open_readonly(&c2.db).unwrap();
    assert!(
        check::missing_price_days(r.conn(), at(13, 9))
            .unwrap()
            .is_empty()
    );
}

#[test_id(tdcf2x3)]
#[test]
fn a_thin_price_day_raises_a_coverage_alarm() {
    let (e, mut http) = loaded();
    // Next day tcgcsv serves almost no prices.
    let mut v: Value = serde_json::from_slice(&http.prices[&23405]).unwrap();
    v["results"].as_array_mut().unwrap().truncate(10);
    http.prices.insert(23405, serde_json::to_vec(&v).unwrap());
    http.prices.insert(23451, br#"{"results":[]}"#.to_vec());
    priced_on(&e, &http, "2026-10-13T20:05:44+0000", at(13, 21));
    let c = Catalog::open_readonly(&e.db).unwrap();
    assert!(
        check::run(c.conn(), at(13, 23))
            .unwrap()
            .iter()
            .any(|a| a.kind == "low_price_coverage")
    );
}

// ---- sp-5zcm06: two official printings that share a display variant ---------

#[test_id(tf86bmo)]
#[test]
fn two_printings_sharing_set_number_variant_name_and_finish_both_apply() {
    use dumpstar_swu::apply::apply;
    use dumpstar_swu::landing::{Provenance, sha256_hex};
    let bytes = read("off-sec-shared-standard.json");
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::open_writer(&dir.path().join("shared.sqlite")).unwrap();
    let prov = Provenance {
        source: "official".into(),
        url: "https://official.test/api/cards?page=1".into(),
        fetched_at: "2026-10-13T00:00:00Z".into(),
        sha256: sha256_hex(&bytes),
        bytes: bytes.len() as u64,
        as_of: None,
    };
    let r = apply(&mut catalog, &bytes, &prov).unwrap();
    assert_eq!(r.printings, 2);
    let conn = catalog.conn();
    let mut s = conn
        .prepare(
            "SELECT printing_id, set_code, number, variant, variant_code, finish
             FROM printings ORDER BY printing_id",
        )
        .unwrap();
    let rows: Vec<(String, String, String, String, String, String)> = s
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    let row = |uid: &str, code: &str| {
        (
            uid.to_string(),
            "SEC".to_string(),
            "1125".to_string(),
            "Standard".to_string(),
            code.to_string(),
            "Normal".to_string(),
        )
    };
    assert_eq!(rows, vec![row("9911251036", "36"), row("9911251037", "37")]);
}

// ---- release dates ----------------------------------------------------------

#[test_id(t6yahn5)]
#[test]
fn the_recorded_load_carries_each_sets_release_date_and_names_a_set_without_one() {
    let (e, _) = loaded();
    let c = Catalog::open_readonly(&e.db).unwrap();
    let date: Option<String> = c
        .conn()
        .query_row(
            "SELECT release_date FROM sets WHERE set_code = 'SOR'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(date.as_deref(), Some("2024-03-08"));
    assert_eq!(
        count(
            c.conn(),
            "SELECT COUNT(*) FROM sets WHERE release_date IS NULL"
        ),
        0
    );
    assert!(alarms(c.conn(), "set_without_release_date").is_empty());

    // A later official refresh (which carries no date) must not blank it.
    let http = sor();
    sync_official(&e, &http, at(14, 4));
    let c = Catalog::open_readonly(&e.db).unwrap();
    assert_eq!(
        count(
            c.conn(),
            "SELECT COUNT(*) FROM sets WHERE release_date = '2024-03-08'"
        ),
        2
    );

    // A set no source dates is reported by name, not left silently NULL.
    let w = Catalog::open_writer(&e.db).unwrap();
    w.conn()
        .execute(
            "INSERT INTO sets (set_code, name, sort_order) VALUES ('ZZZ', 'Undated', 0)",
            [],
        )
        .unwrap();
    drop(w);
    sync_tcgcsv(
        &e,
        &Recorded {
            last_updated: "2026-10-15T00:00:00".into(),
            ..sor()
        },
        at(15, 4),
    );
    let c = Catalog::open_readonly(&e.db).unwrap();
    assert_eq!(alarms(c.conn(), "set_without_release_date"), vec!["ZZZ"]);
}

#[test_id(tzdyg84)]
#[test]
fn a_set_no_source_dates_takes_its_date_from_the_remedial_dataset() {
    let (e, _) = loaded();
    let w = Catalog::open_writer(&e.db).unwrap();
    w.conn()
        .execute(
            "INSERT INTO sets (set_code, name, sort_order) VALUES ('SHD', 'Shadows of the Galaxy', 1)",
            [],
        )
        .unwrap();
    drop(w);
    sync_tcgcsv(
        &e,
        &Recorded {
            last_updated: "2026-10-15T00:00:00".into(),
            ..sor()
        },
        at(15, 4),
    );
    let c = Catalog::open_readonly(&e.db).unwrap();
    let date: Option<String> = c
        .conn()
        .query_row(
            "SELECT release_date FROM sets WHERE set_code = 'SHD'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(date.as_deref(), Some("2024-07-12"));
    assert!(alarms(c.conn(), "set_without_release_date").is_empty());
}

#[test_id(tg1d2ry)]
#[test]
fn the_styled_text_keeps_the_official_inline_icons() {
    let page = official::parse_page(&read("off-single-uid.json")).unwrap();
    let html = page.payload.cards[0].rules_html.as_deref().unwrap();
    assert!(html.contains("icon_exhaust"));
    assert!(html.contains("icon_cost_1"));
    assert!(html.contains("Epic Action:"));
}

/// Every icon the catalog's styled text references has a manifest entry whose
/// file is in the repository's remedial asset set (sp-el3uaa).
#[test_id(teijmdk)]
#[test]
fn every_inline_icon_in_the_styled_text_has_a_manifest_entry() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/remedial/inline-icons");
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let mut entries = BTreeSet::new();
    for e in manifest["icons"].as_array().unwrap() {
        let file = e["file"].as_str().unwrap();
        assert!(
            dir.join(file).is_file(),
            "{file} is in the manifest, not on disk"
        );
        assert!(!e["alt"].as_str().unwrap().is_empty());
        assert!(e["source_url"].as_str().unwrap().ends_with(file));
        assert!(!e["retrieved"].as_str().unwrap().is_empty());
        entries.insert(file.to_string());
    }

    let mut fixtures_read = vec![
        "off-single-uid.json".to_string(),
        "off-cards-p2.json.gz".into(),
    ];
    for n in 1..=10 {
        fixtures_read.push(format!("official-sor-pages/sor-page{n}.json.gz"));
    }
    // The captured bytes, localised entries included: every <img> in any
    // styled-text field.
    let mut referenced = BTreeSet::new();
    for f in &fixtures_read {
        let raw = String::from_utf8(read(f)).unwrap();
        for part in raw.split("ffg-prod-uploads.s3.amazonaws.com/").skip(1) {
            let file = part.split('"').next().unwrap().trim_start_matches('/');
            let file = file.split('\\').next().unwrap();
            referenced.insert(file.to_string());
        }
    }
    assert!(referenced.contains("icon_exhaust_0c450d09d4.png"));
    let missing: Vec<_> = referenced.difference(&entries).collect();
    assert!(
        missing.is_empty(),
        "icons with no manifest entry: {missing:?}"
    );
}

#[test_id(t0ygp3g)]
#[test]
fn the_apply_job_stores_the_styled_text_and_updates_it_in_place() {
    use dumpstar_swu::landing::Provenance;
    let e = env();
    let mut catalog = Catalog::open_writer(&e.db).unwrap();
    let bytes = read("off-single-uid.json");
    let prov = |sha: &str| Provenance {
        source: dumpstar_swu::swu::SRC_OFFICIAL.into(),
        url: "https://official.test/x".into(),
        fetched_at: "2026-10-15T00:00:00Z".into(),
        sha256: sha.into(),
        bytes: 1,
        as_of: None,
    };
    dumpstar_swu::apply::apply(&mut catalog, &bytes, &prov("a")).unwrap();
    let html: String = catalog
        .conn()
        .query_row("SELECT html FROM card_text_styled", [], |r| r.get(0))
        .unwrap();
    assert!(html.contains("icon_exhaust") && html.contains("icon_cost_1"));
    let edited = String::from_utf8(bytes)
        .unwrap()
        .replace("Shield token", "Shield tokens");
    dumpstar_swu::apply::apply(&mut catalog, edited.as_bytes(), &prov("b")).unwrap();
    assert_eq!(
        count(catalog.conn(), "SELECT COUNT(*) FROM card_text_styled"),
        1
    );
    let html: String = catalog
        .conn()
        .query_row("SELECT html FROM card_text_styled", [], |r| r.get(0))
        .unwrap();
    assert!(html.contains("Shield tokens"));
}

#[test_id(tc8uyvx)]
#[test]
fn apply_stores_the_official_mark_and_sort_value_of_every_rarity() {
    let (e, _) = loaded();
    let conn = Connection::open(&e.db).unwrap();
    let mark = |name: &str| -> (String, String, i64) {
        conn.query_row(
            "SELECT character, color, sort_value FROM rarity_marks WHERE name = ?1",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    };
    assert_eq!(mark("Legendary"), ("L".into(), "#00c8f3".into(), 5));
    assert_eq!(mark("Common"), ("C".into(), "#964d02".into(), 2));
    assert_eq!(mark("Special"), ("S".into(), "#000000".into(), 1));
    assert_eq!(
        count(
            &conn,
            "SELECT COUNT(DISTINCT rarity) FROM printings p
             WHERE rarity IS NOT NULL AND NOT EXISTS (SELECT 1 FROM rarity_marks m WHERE m.name = p.rarity)"
        ),
        0,
        "every rarity a printing carries has a mark"
    );
}

// ---- numbering (sp-u4wa0d) --------------------------------------------------

fn card_at(conn: &Connection, set: &str, number: &str, variant: &str) -> Vec<String> {
    let mut s = conn
        .prepare(
            "SELECT DISTINCT c.name || COALESCE(', ' || c.subtitle, '') FROM printings p
               JOIN cards c ON c.card_id = p.card_id
              WHERE p.set_code=?1 AND p.number=?2 AND p.variant=?3 ORDER BY 1",
        )
        .unwrap();
    s.query_map([set, number, variant], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test_id(t5asxqi)]
#[test]
fn sor_base_numbers_are_the_real_set_and_promos_live_in_sorp() {
    let (e, _) = loaded();
    let c = Catalog::open_readonly(&e.db).unwrap();
    let conn = c.conn();
    // The official SOR list: #1 Director Krennic, #2 Iden Versio, #3 Chewbacca.
    assert_eq!(
        card_at(conn, "SOR", "1", "Standard"),
        ["Director Krennic, Aspiring to Authority"]
    );
    assert_eq!(
        card_at(conn, "SOR", "2", "Standard"),
        ["Iden Versio, Inferno Squad Commander"]
    );
    assert_eq!(
        card_at(conn, "SOR", "3", "Standard"),
        ["Chewbacca, Walking Carpet"]
    );
    // No event or prize printing is filed in SOR.
    assert_eq!(
        count(
            conn,
            "SELECT COUNT(*) FROM printings WHERE set_code='SOR' AND (variant IN ('Weekly Play','Prerelease Promo','Prerelease Judge') OR variant LIKE 'SS %')"
        ),
        0
    );
    assert_eq!(
        card_at(conn, "SORP", "1", "Weekly Play"),
        ["Battlefield Marine"]
    );
    assert_eq!(
        card_at(conn, "SORP", "1", "Prerelease Promo"),
        ["Darth Vader, Dark Lord of the Sith"]
    );
    assert_eq!(
        count(
            conn,
            "SELECT COUNT(*) FROM printings WHERE set_code IN ('SOR','SORP')"
        ),
        991
    );
    assert_eq!(
        count(
            conn,
            "SELECT COUNT(*) FROM sets WHERE set_code='SORP' AND category='Weekly Play Promos'"
        ),
        1
    );
    // A re-sync reproduces it, and the invariants hold.
    assert_eq!(check::numbering(conn).unwrap(), vec![]);
}

#[test_id(t1weciu)]
#[test]
fn the_numbering_alarm_names_a_collision_and_a_gap() {
    let (e, _) = loaded();
    {
        let w = Catalog::open_writer(&e.db).unwrap();
        // A Weekly Play card filed at a base number, as SOR once was.
        w.conn()
            .execute_batch(
                "PRAGMA foreign_keys=OFF;
                 INSERT INTO cards (card_id, name) VALUES ('x','Intruder');
                 INSERT INTO printings (printing_id, card_id, set_code, number, variant, variant_code, finish)
                   VALUES ('xp','x','SOR','1','Standard','99','Normal');
                 DELETE FROM printings WHERE set_code='SOR' AND number='3' AND variant='Standard';",
            )
            .unwrap();
    }
    let c = Catalog::open_readonly(&e.db).unwrap();
    let kinds: Vec<String> = check::numbering(c.conn())
        .unwrap()
        .into_iter()
        .map(|a| a.kind)
        .collect();
    assert_eq!(kinds, ["number_collision", "standard_numbering_gap"]);
}

#[test_id(te2fsi4)]
#[test]
fn datalint_flags_an_out_of_range_standard_number_and_a_truncated_subtitle() {
    let (e, _) = loaded();
    {
        let w = Catalog::open_writer(&e.db).unwrap();
        w.conn()
            .execute_batch(
                "PRAGMA foreign_keys=OFF;
                 INSERT INTO cards (card_id, name, subtitle) VALUES ('jj','Jar Jar Binks','Mesa Propose…');
                 INSERT INTO printings (printing_id, card_id, set_code, number, variant, variant_code, finish)
                   VALUES ('jjp','jj','SOR','1143','Standard','99','Normal');",
            )
            .unwrap();
    }
    let c = Catalog::open_readonly(&e.db).unwrap();
    let got: Vec<(String, String)> = check::datalint(c.conn())
        .unwrap()
        .into_iter()
        .map(|a| (a.kind, a.key))
        .collect();
    assert_eq!(
        got,
        [
            ("number_out_of_range".to_string(), "SOR/1143".to_string()),
            ("truncated_subtitle".to_string(), "jj".to_string())
        ]
    );
}

#[test_id(tu3fx6e)]
#[test]
fn a_foil_printing_never_keeps_its_foil_scan_where_a_normal_one_exists() {
    let (e, _) = loaded();
    let c = Catalog::open_readonly(&e.db).unwrap();
    let conn = c.conn();
    // SOR #1-5 are the real set, Standard.
    for (n, name) in [
        ("1", "Director Krennic"),
        ("2", "Iden Versio"),
        ("3", "Chewbacca"),
        ("4", "Chirrut"),
        ("5", "Luke Skywalker"),
    ] {
        let got = card_at(conn, "SOR", n, "Standard");
        assert!(got.iter().any(|g| g.contains(name)), "SOR {n}: {got:?}");
    }
    // A foil shares its Normal sibling's scan (same set, number, variant).
    assert_eq!(
        count(
            conn,
            "SELECT COUNT(*) FROM printings f JOIN printings n
               ON n.set_code=f.set_code AND n.number=f.number AND n.variant=f.variant AND n.finish='Normal'
             WHERE f.finish='Foil' AND n.image_url IS NOT NULL AND f.image_url IS NOT n.image_url"
        ),
        0
    );
    // A foil-only printing whose card has a Normal scan elsewhere takes it.
    assert_eq!(
        count(
            conn,
            "SELECT COUNT(*) FROM printings f WHERE f.finish='Foil' AND f.image_url LIKE '%Foil%'
               AND EXISTS (SELECT 1 FROM printings n WHERE n.card_id=f.card_id AND n.finish='Normal'
                           AND n.image_url IS NOT NULL AND n.image_url NOT LIKE '%Foil%')"
        ),
        0
    );
    // The recorded load names no image of another card and no wrong group.
    assert_eq!(check::image_wrong_card(conn).unwrap(), vec![]);
    assert_eq!(check::wrong_group(conn).unwrap(), vec![]);
}

#[test_id(td72a5u)]
#[test]
fn an_image_of_another_card_and_a_wrong_group_are_alarmed() {
    let (e, _) = loaded();
    {
        let w = Catalog::open_writer(&e.db).unwrap();
        let normal = uid_of(w.conn(), "SOR", "48", "Standard", "Foil");
        w.conn()
            .execute(
                "UPDATE printings SET image_url='https://x/card_0131048en_base_Consular_Security_Force_Foil.png' WHERE printing_id=?1",
                [&normal],
            )
            .unwrap();
        // A Standard SOR printing priced from the Weekly Play group.
        let std1 = uid_of(w.conn(), "SOR", "2", "Standard", "Normal");
        w.conn()
            .execute(
                "INSERT INTO tcgcsv_products (product_id, group_id, name, number) VALUES (999999, 23451, 'Iden Versio', '2/20')",
                [],
            )
            .unwrap();
        w.conn()
            .execute(
                "INSERT INTO printing_source_id (source, source_id, sub_type_name, printing_id) VALUES ('tcgcsv','999999','Normal',?1)",
                [&std1],
            )
            .unwrap();
    }
    let c = Catalog::open_readonly(&e.db).unwrap();
    let img = check::image_wrong_card(c.conn()).unwrap();
    assert_eq!(img.len(), 1, "{img:?}");
    assert_eq!(img[0].kind, "image_wrong_card");
    let grp = check::wrong_group(c.conn()).unwrap();
    assert_eq!(grp.len(), 1, "{grp:?}");
    assert_eq!(grp[0].kind, "wrong_group");
    drop(c);

    // The card list's addresses are percent-encoded and drop the name's
    // apostrophe or slash; a shorter card name sits inside each of these.
    let w = Catalog::open_writer(&e.db).unwrap();
    let scan = |number: &str, name: &str, stem: &str| {
        let id = uid_of(w.conn(), "SOR", number, "Standard", "Normal");
        w.conn()
            .execute(
                "UPDATE cards SET name=?2 WHERE card_id=
                   (SELECT card_id FROM printings WHERE printing_id=?1)",
                [&id, name],
            )
            .unwrap();
        w.conn()
            .execute(
                "UPDATE printings SET image_url=?2 WHERE printing_id=?1",
                [
                    &id,
                    &format!("https://x/0001_SWH01_CVXUX_{stem}_EN-400x557.webp"),
                ],
            )
            .unwrap();
        id
    };
    scan("1", "Snowtrooper", "Snowtrooper");
    scan("2", "Disciples' Devotion", "Disciples%20Devotion");
    scan(
        "3",
        "Scout/Snowtrooper Lieutenant",
        "ScoutSnowtrooper%20Lieutenant",
    );
    let before: Vec<String> = check::image_wrong_card(w.conn())
        .unwrap()
        .into_iter()
        .map(|a| a.key)
        .collect();
    assert_eq!(before, [img[0].key.clone()]);
    // One that names another card still alarms.
    let wrong = scan("4", "Devotion", "ScoutSnowtrooper%20Lieutenant");
    let after = check::image_wrong_card(w.conn()).unwrap();
    assert_eq!(after.len(), 2, "{after:?}");
    assert!(after.iter().any(|a| a.key == wrong), "{after:?}");
}

#[test_id(tc0pfc2)]
#[test]
fn the_two_real_misfiled_hyperspace_printings_stay_in_sorp_and_foil_scans_stay_off_across_a_rederive()
 {
    let (e, _http) = loaded();
    let check_state = |e: &Env| {
        let c = Catalog::open_readonly(&e.db).unwrap();
        let conn = c.conn();
        // Luke 1/2 (Event Exclusive, group 23454) and Vader's Lightsaber 04/20
        // (Weekly Play, group 23451), which the official API labels Hyperspace
        // under SOR.
        for (uid, variant) in [
            ("6202608327", "Event Exclusive"),
            ("3911333113", "Weekly Play"),
        ] {
            let (set, v): (String, String) = conn
                .query_row(
                    "SELECT set_code, variant FROM printings WHERE printing_id LIKE ?1",
                    [format!("%{uid}%")],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap_or_else(|e| panic!("{uid}: {e}"));
            assert_eq!((set.as_str(), v.as_str()), ("SORP", variant), "{uid}");
        }
        assert_eq!(
            count(
                conn,
                "SELECT COUNT(*) FROM printings f JOIN printings n
                   ON n.set_code=f.set_code AND n.number=f.number AND n.variant=f.variant AND n.finish='Normal'
                 WHERE f.finish='Foil' AND n.image_url IS NOT NULL AND f.image_url IS NOT n.image_url"
            ),
            0
        );
    };
    check_state(&e);
    // Re-apply every landed payload, as a deploy that raises the derivation does.
    {
        let mut w = Catalog::open_writer(&e.db).unwrap();
        let n = w
            .reapply_landed_at(&e.raw, dumpstar_swu::swu::SRC_OFFICIAL, 99)
            .unwrap();
        assert!(n > 0, "nothing was re-derived");
        let again = w
            .reapply_landed_at(&e.raw, dumpstar_swu::swu::SRC_OFFICIAL, 99)
            .unwrap();
        assert_eq!(again, 0);
    }
    check_state(&e);
}

// ---- weekly play Hyperspace art (sp-u6tc6b) ------------------------------------

/// One weekly play set (`LAWP`) as the official API lists it: the main set's
/// Standard card, Weekly Play 1 and its foil twin, and the run's new foil
/// finish at 21, which has its own art and no Normal at its number.
fn weekly_play_set() -> Vec<u8> {
    use serde_json::json;
    let entry = |id: u32, uid: &str, serial: &str, variant: &str, art: &str| {
        json!({
            "id": id,
            "attributes": {
                "title": "Saw Gerrera", "subtitle": null, "cardId": "9900000001",
                "cardUid": uid, "serialCode": serial, "hyperspace": false, "showcase": false,
                "cost": 3, "power": 2, "hp": 4, "artist": "Test Artist",
                "updatedAt": "2026-10-18T00:00:00.000Z",
                "expansion": {"data": {"id": 31, "attributes": {"code": "LAW", "name": "A Lawless Time", "sortValue": 10}}},
                "variantTypes": {"data": [{"id": 1, "attributes": {"name": variant}}]},
                "rarity": {"data": {"id": 2, "attributes": {"name": "Uncommon"}}},
                "artFront": {"data": {"attributes": {"url": format!("https://cdn.test/{art}.png")}}}
            }
        })
    };
    let data = vec![
        entry(1, "9000000001", "06360001", "Standard", "std_Saw_Gerrera"),
        entry(
            2,
            "9000000002",
            "0160001",
            "Weekly Play",
            "wp_Saw_Gerrera_OP",
        ),
        entry(
            3,
            "9000000003",
            "0135001",
            "Weekly Play Foil",
            "wp_Saw_Gerrera_OP_Foil",
        ),
        entry(
            4,
            "9000000004",
            "0135021",
            "Weekly Play Foil",
            "hs_Saw_Gerrera_OP_Foil",
        ),
    ];
    serde_json::to_vec(&json!({
        "data": data,
        "meta": {"pagination": {"page": 1, "pageSize": 100, "pageCount": 1, "total": 4}}
    }))
    .unwrap()
}

fn apply_weekly_play_set() -> (tempfile::TempDir, Catalog) {
    use dumpstar_swu::apply::apply;
    use dumpstar_swu::landing::{Provenance, sha256_hex};
    let bytes = weekly_play_set();
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::open_writer(&dir.path().join("shared.sqlite")).unwrap();
    let prov = Provenance {
        source: "official".into(),
        url: "https://official.test/api/cards?page=1".into(),
        fetched_at: "2026-10-18T00:00:00Z".into(),
        sha256: sha256_hex(&bytes),
        bytes: bytes.len() as u64,
        as_of: None,
    };
    apply(&mut catalog, &bytes, &prov).unwrap();
    (dir, catalog)
}

#[test_id(tf3r5e1)]
#[test]
fn a_weekly_play_hyperspace_foil_keeps_its_own_art_not_the_standard_cards() {
    let (_dir, c) = apply_weekly_play_set();
    let image = |number: &str, finish: &str| -> String {
        c.conn()
            .query_row(
                "SELECT image_url FROM printings WHERE set_code='LAWP' AND number=?1 AND finish=?2",
                [number, finish],
                |r| r.get(0),
            )
            .unwrap()
    };
    // The foil twin at 1 shows its Normal scan, as before.
    assert_eq!(image("1", "Foil"), image("1", "Normal"));
    // The foil-only 21 keeps the scan the source gives it.
    assert_eq!(
        image("21", "Foil"),
        "https://cdn.test/hs_Saw_Gerrera_OP_Foil.png"
    );
    assert_ne!(image("21", "Foil"), image("1", "Normal"));
    assert_eq!(check::variant_image_shared(c.conn()).unwrap(), vec![]);
}

#[test_id(t60ne3c)]
#[test]
fn the_variant_image_alarm_names_a_weekly_play_printing_sharing_its_siblings_art() {
    let (_dir, c) = apply_weekly_play_set();
    c.conn()
        .execute(
            "UPDATE printings SET image_url = (SELECT image_url FROM printings WHERE set_code='LAW')
              WHERE set_code='LAWP' AND number='21'",
            [],
        )
        .unwrap();
    let got = check::variant_image_shared(c.conn()).unwrap();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].kind, "variant_image_shared");
}

// ---- main set variant art (sp-zu0jve) -------------------------------------------

/// One card of a main set (`ASH`) as the official API lists it: Standard at 1,
/// Hyperspace at 268, the Hyperspace foil finish at 535 (no Normal at its
/// number), and the Foil Prestige at 844 as the positive control.
fn main_set_variants() -> Vec<u8> {
    use serde_json::json;
    let entry = |id: u32, uid: &str, serial: &str, variant: &str, art: &str| {
        json!({
            "id": id,
            "attributes": {
                "title": "The Armorer", "subtitle": "Steel Shapes Us", "cardId": "9900000002",
                "cardUid": uid, "serialCode": serial, "hyperspace": false, "showcase": false,
                "cost": 3, "power": 2, "hp": 4, "artist": "Test Artist",
                "updatedAt": "2026-10-18T00:00:00.000Z",
                "expansion": {"data": {"id": 32, "attributes": {"code": "ASH", "name": "Ashes of the Empire", "sortValue": 99}}},
                "variantTypes": {"data": [{"id": 1, "attributes": {"name": variant}}]},
                "rarity": {"data": {"id": 2, "attributes": {"name": "Rare"}}},
                "artFront": {"data": {"attributes": {"url": format!("https://cdn.test/{art}.png")}}}
            }
        })
    };
    let data = vec![
        entry(1, "9100000001", "08010001", "Standard", "std"),
        entry(2, "9100000002", "08020268", "Hyperspace", "hs"),
        entry(3, "9100000003", "08320535", "Hyperspace Foil", "hs_foil"),
        entry(4, "9100000004", "08330844", "Foil Prestige", "prestige"),
    ];
    serde_json::to_vec(&json!({
        "data": data,
        "meta": {"pagination": {"page": 1, "pageSize": 100, "pageCount": 1, "total": 4}}
    }))
    .unwrap()
}

fn apply_bytes(bytes: Vec<u8>) -> (tempfile::TempDir, Catalog) {
    use dumpstar_swu::apply::apply;
    use dumpstar_swu::landing::{Provenance, sha256_hex};
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::open_writer(&dir.path().join("shared.sqlite")).unwrap();
    let prov = Provenance {
        source: "official".into(),
        url: "https://official.test/api/cards?page=1".into(),
        fetched_at: "2026-10-18T00:00:00Z".into(),
        sha256: sha256_hex(&bytes),
        bytes: bytes.len() as u64,
        as_of: None,
    };
    apply(&mut catalog, &bytes, &prov).unwrap();
    (dir, catalog)
}

#[test_id(tg7bg74)]
#[test]
fn a_main_set_hyperspace_foil_above_the_standard_range_keeps_its_own_art() {
    let (_dir, c) = apply_bytes(main_set_variants());
    let image = |number: &str| -> String {
        c.conn()
            .query_row(
                "SELECT image_url FROM printings WHERE set_code='ASH' AND number=?1",
                [number],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(image("535"), "https://cdn.test/hs_foil.png");
    assert_eq!(image("268"), "https://cdn.test/hs.png");
    assert_eq!(image("844"), "https://cdn.test/prestige.png");
    assert_ne!(image("535"), image("1"));
    assert_eq!(check::variant_image_shared(c.conn()).unwrap(), vec![]);
}

#[test_id(t1m56cy)]
#[test]
fn the_variant_image_alarm_covers_main_sets_and_names_the_set() {
    let (_dir, c) = apply_bytes(main_set_variants());
    c.conn()
        .execute(
            "UPDATE printings SET image_url = (SELECT image_url FROM printings WHERE number='1')
              WHERE number='535'",
            [],
        )
        .unwrap();
    let got = check::variant_image_shared(c.conn()).unwrap();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].kind, "variant_image_shared");
    assert!(
        got[0].detail.starts_with("ASH Hyperspace 535 Foil"),
        "{got:?}"
    );
}

fn rules_of(title: &str, ty: &str, fields: Value) -> Option<String> {
    let mut a = json!({
        "title": title, "subtitle": null, "cardUid": "9100", "cardNumber": 1,
        "serialCode": "0101001", "cardId": null, "text": null,
        "expansion": {"data": {"attributes": {"code": "SOR", "name": "Spark of Rebellion", "sortValue": 1}}},
        "variantTypes": {"data": [{"attributes": {"name": "Standard", "foil": false}}]},
        "rarity": {"data": {"attributes": {"name": "Common"}}},
        "type": {"data": {"attributes": {"name": ty}}}
    });
    for (k, v) in fields.as_object().unwrap() {
        a[k] = v.clone();
    }
    let raw = serde_json::to_vec(
        &json!({"data": [{"id": 1, "attributes": a}], "meta": {"pagination": {"pageCount": 1}}}),
    )
    .unwrap();
    official::parse_page(&raw).unwrap().payload.cards[0]
        .rules_text
        .clone()
}

#[test_id(tpqvr21)]
#[test]
fn director_krennics_clause_is_stated_once() {
    let t = rules_of(
        "Director Krennic",
        "Leader",
        json!({
            "text": "Each friendly damaged unit gets +1/+0. ",
            "deployBox": "Restore 2 (When this unit attacks, heal 2 damage from your base.)\n\nEach friendly damaged unit gets +1/+0.",
            "epicAction": "Epic Action: If you control 5 or more resources, deploy this leader. "
        }),
    )
    .unwrap();
    assert_eq!(t.matches("Each friendly damaged unit").count(), 1, "{t}");
    assert!(t.contains("Restore 2") && t.contains("Epic Action"), "{t}");
}

#[test_id(tt8ofzp)]
#[test]
fn an_upgrade_without_text_prints_its_stat_line() {
    let t = rules_of(
        "Resilient",
        "Upgrade",
        json!({"text": null, "upgradePower": 0, "upgradeHp": 3}),
    );
    assert_eq!(t.as_deref(), Some("Attached unit gets +0/+3."));
    let t = rules_of(
        "Armor of Fortune",
        "Upgrade",
        json!({"text": "Plot", "upgradePower": 0, "upgradeHp": 2}),
    )
    .unwrap();
    assert_eq!(t, "Plot\nAttached unit gets +0/+2.");
    let t = rules_of(
        "Bolstered Endurance",
        "Upgrade",
        json!({"text": "Attach to a Force unit.", "upgradePower": 1, "upgradeHp": 1}),
    )
    .unwrap();
    assert_eq!(t, "Attach to a Force unit.\nAttached unit gets +1/+1.");
}

#[test_id(tz7lytm)]
#[test]
fn a_leaders_sides_are_kept_apart() {
    let t = rules_of(
        "Anakin Skywalker",
        "Leader",
        json!({
            "text": "Action [Exhaust]: Use the Force.",
            "deployBox": "Action [Exhaust]: Use the Force. If you do, draw a card.",
            "epicAction": "Epic Action: Deploy this leader."
        }),
    )
    .unwrap();
    assert_eq!(
        t,
        "Action [Exhaust]: Use the Force.\nEpic Action: Deploy this leader.\nDeployed:\nAction [Exhaust]: Use the Force. If you do, draw a card."
    );
}

#[test_id(t0opies)]
#[test]
fn a_stripped_icon_leaves_no_stray_space() {
    let t = rules_of(
        "Test",
        "Event",
        json!({"text": "The Force is with you .\nYou may use the Force . If you do,  draw."}),
    )
    .unwrap();
    assert_eq!(
        t,
        "The Force is with you.\nYou may use the Force. If you do, draw."
    );
}

#[test_id(tqraxni)]
#[test]
fn devotions_granted_restore_has_its_number() {
    let raw = keyword_page(
        &["Restore"],
        "Attached unit gains Restore 2. (When this unit attacks, heal 2 damage from your base.)",
        json!({"type": {"data": {"attributes": {"name": "Upgrade"}}}}),
    );
    let page = official::parse_page(&raw).unwrap();
    assert_eq!(page.payload.cards[0].keywords[0].value, Some(2));
    assert!(page.payload.alarms.is_empty(), "{:?}", page.payload.alarms);
}

#[test_id(tpu92tq)]
#[test]
fn an_arena_less_unit_that_attaches_is_an_upgrade() {
    let page = official::parse_page(&keyword_page(
        &[],
        "Attach to a VEHICLE unit.",
        json!({"title": "Hardpoint Heavy Blaster", "cardId": "SOR_121",
               "arenas": {"data": []}}),
    ))
    .unwrap();
    assert_eq!(page.payload.cards[0].card_type.as_deref(), Some("Upgrade"));
    let page = official::parse_page(&keyword_page(
        &[],
        "Raid 2",
        json!({"arenas": {"data": [{"attributes": {"name": "Space"}}]}}),
    ))
    .unwrap();
    assert_eq!(page.payload.cards[0].card_type.as_deref(), Some("Unit"));
}

#[test_id(twk6a0x)]
#[test]
fn the_unique_mark_in_rules_text_reads_as_the_word() {
    let page = official::parse_page(&keyword_page(
        &["Ambush"],
        "While you control another non-<uq> unit, this unit gains Ambush.",
        json!({"title": "AT-ST Raider", "cardId": "ASH_98"}),
    ))
    .unwrap();
    assert_eq!(
        page.payload.cards[0].rules_text.as_deref(),
        Some("While you control another non-Unique unit, this unit gains Ambush.")
    );
    assert!(!official::has_markup("2 < 3 and 5 > 4"));
    assert!(official::has_markup("<b>x</b>"));
}

/// The keyword rule (sp-gww4nf), one case per card the walk named: the text is
/// what the card's rules say, the expectation is (granted, conditional).
fn classified(keywords: &[&str], text: &str) -> Vec<(String, bool, bool)> {
    let page = official::parse_page(&keyword_page(keywords, text, json!({}))).unwrap();
    page.payload.cards[0]
        .keywords
        .iter()
        .map(|k| (k.name.clone(), k.granted, k.conditional))
        .collect()
}

#[test_id(t9x3sql)]
#[test]
fn a_keyword_the_card_has_under_a_condition_is_own_and_conditional() {
    // Moff Gideon (ASH-8), Shin Hati (ASH-49), Mandalorian Flagship (ASH-113).
    for (kw, text) in [
        (
            "Sentinel",
            "While you control another Imperial unit, this unit gains Sentinel.",
        ),
        (
            "Sentinel",
            "While you control a Cunning unit, this unit gains Sentinel.",
        ),
        (
            "Ambush",
            "While you control a leader unit, this unit gains Ambush.",
        ),
    ] {
        assert_eq!(
            classified(&[kw], text),
            [(kw.to_string(), false, true)],
            "{text}"
        );
    }
}

#[test_id(tre35u3)]
#[test]
fn a_unit_that_gains_each_listed_keyword_has_them_as_its_own() {
    // Moff Gideon (ASH-8), sp-eu0o9a.
    for (text, conditional) in [
        (
            "While you control another Imperial unit, this unit gains each of the following keywords: Ambush, Sentinel.",
            true,
        ),
        (
            "This unit gains each of the following keywords:\n*Ambush*\n*Sentinel*",
            false,
        ),
    ] {
        assert_eq!(
            classified(&["Ambush", "Sentinel"], text),
            [
                ("Ambush".to_string(), false, conditional),
                ("Sentinel".to_string(), false, conditional)
            ],
            "{text}"
        );
    }
}

#[test_id(tqxch5u)]
#[test]
fn a_keyword_given_to_another_unit_is_granted() {
    // Vigilant Honor Guards (SOR-48) gains Sentinel only on a condition: own.
    assert_eq!(
        classified(
            &["Sentinel"],
            "While you control a Vigilance unit, this unit gains Sentinel."
        ),
        [("Sentinel".to_string(), false, true)]
    );
    assert_eq!(
        classified(&["Ambush"], "Friendly Imperial units gain Ambush."),
        [("Ambush".to_string(), true, false)]
    );
    assert_eq!(
        classified(
            &["Sentinel"],
            "Attach to a unit. Attached unit gains Sentinel."
        ),
        [("Sentinel".to_string(), true, false)]
    );
}

#[test_id(tc7dacr)]
#[test]
fn a_keyword_the_text_removes_is_neither() {
    // Poe Dameron (ASH-40).
    assert!(classified(&["Sentinel"], "All units lose Sentinel.").is_empty());
    assert_eq!(
        classified(&["Sentinel"], "Sentinel\nOther units lose Sentinel."),
        [("Sentinel".to_string(), false, false)]
    );
}

#[test_id(tojwxoz)]
#[test]
fn a_clause_tail_is_not_a_keyword_list() {
    assert_eq!(
        classified(&["Ambush"], "While you control a leader unit, Ambush."),
        [("Ambush".to_string(), true, false)]
    );
}

#[test_id(twj9piy)]
#[test]
fn icons_are_written_in_one_canonical_form() {
    let t = |s: &str| rules_of("Test", "Event", json!({"text": s})).unwrap();
    assert_eq!(
        t("When Defeated: You may disclose HeroismHeroism. If you do, draw."),
        "When Defeated: You may disclose [Heroism] [Heroism]. If you do, draw."
    );
    assert_eq!(
        t("Action [Exhaust, use the Force ]: Play a Villainy card."),
        "Action [Exhaust, use the Force]: Play a Villainy card."
    );
    assert_eq!(t("Play a <Heroism> unit."), "Play a [Heroism] unit.");
    assert!(official::icon_defect("disclose HeroismHeroism").is_some());
    assert!(official::icon_defect("use the Force ]").is_some());
    assert!(official::icon_defect("disclose [Heroism] [Heroism]").is_none());
}
