//! Every printing TCGplayer sells carries its TCGplayer product id, so its
//! price (sp-9uiu2z), on recorded tcgcsv payloads for Star Wars: Unlimited
//! (category 79) and the official catalog of the six sets Jump to Lightspeed
//! through Homeworlds. The recordings are the full tcgcsv products of those
//! sets and the official entries trimmed to the fields the parser reads
//! (`fixtures/swu/README.md`).

#[macro_use]
extern crate spira_test_id;

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeZone, Utc};
use dumpstar_swu::crosswalk::{Extra, OfficialPrinting, Remedial, join, join_with};
use dumpstar_swu::fetch::Fetch;
use dumpstar_swu::job::run_once;
use dumpstar_swu::swu::{OfficialRoute, OfficialSource, TcgcsvSource};
use dumpstar_swu::tcgcsv::{GroupInfo, GroupKind, ProductRecord};
use dumpstar_swu::{Catalog, check};
use rusqlite::Connection;

const MAIN_SETS: [&str; 6] = ["JTL", "LOF", "SEC", "LAW", "ASH", "HMW"];
const COSTCO_LEIA: &str = "8379900881";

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

fn at(day: u32, hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, day, hour, 0, 0).unwrap()
}

struct Recorded {
    official_pages: Vec<Vec<u8>>,
    products: BTreeMap<i64, Vec<u8>>,
    prices: BTreeMap<i64, Vec<u8>>,
}

impl Fetch for Recorded {
    fn get(&self, url: &str) -> dumpstar_swu::Result<Vec<u8>> {
        if let Some(rest) = url.split("pagination[page]=").nth(1) {
            let n: usize = rest.split('&').next().unwrap().parse().unwrap();
            return Ok(self.official_pages[n - 1].clone());
        }
        if url.ends_with("last-updated.txt") {
            return Ok(read("last-updated.txt"));
        }
        if url.ends_with("/groups") {
            return Ok(read("swu-groups.json"));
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

fn recorded() -> Recorded {
    let mut products = BTreeMap::new();
    let mut prices = BTreeMap::new();
    for (name, gid) in [
        ("jtl", 23956),
        ("lof", 24279),
        ("sec", 24387),
        ("law", 24572),
        ("ash", 24660),
        ("hmw", 24812),
    ] {
        products.insert(gid, read(&format!("tcgcsv-{name}-{gid}-products.json.gz")));
    }
    prices.insert(24660, read("tcgcsv-ash-24660-prices.json.gz"));
    let mut sets: Vec<&str> = MAIN_SETS.to_vec();
    sets.push("CST");
    Recorded {
        official_pages: sets
            .iter()
            .map(|s| read(&format!("official-trim-{s}.json.gz")))
            .collect(),
        products,
        prices,
    }
}

struct Loaded {
    _dir: tempfile::TempDir,
    db: PathBuf,
}

fn loaded() -> Loaded {
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("raw");
    let db = dir.path().join("shared.sqlite");
    let http = recorded();
    let now = at(13, 4);
    let official = OfficialSource {
        http: &http,
        base: "https://official.test".into(),
        route: OfficialRoute::Legacy,
        crawled_on: None,
        today: "2026-10-13".into(),
    };
    run_once(&official, &raw, &db, now).unwrap();
    let tcgcsv = TcgcsvSource {
        http: &http,
        base: "https://tcgcsv.test".into(),
        last_updated: None,
    };
    run_once(&tcgcsv, &raw, &db, now).unwrap();
    Loaded { _dir: dir, db }
}

fn rows<T>(conn: &Connection, sql: &str, f: impl Fn(&rusqlite::Row) -> T) -> Vec<T> {
    let mut s = conn.prepare(sql).unwrap();
    s.query_map([], |r| Ok(f(r)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

#[test_id(tcmh4u1)]
#[test]
fn the_costco_leia_is_linked_to_its_tcgplayer_product_and_gets_its_market_price() {
    let l = loaded();
    let c = Catalog::open_readonly(&l.db).unwrap();
    let ids: Vec<(String, String)> = rows(
        c.conn(),
        &format!(
            "SELECT source_id, sub_type_name FROM printing_source_id
             WHERE source = 'tcgcsv' AND printing_id = '{COSTCO_LEIA}'"
        ),
        |r| (r.get(0).unwrap(), r.get(1).unwrap()),
    );
    assert_eq!(ids, vec![("719791".to_string(), "Foil".to_string())]);
    let market: f64 = c
        .conn()
        .query_row(
            "SELECT market FROM prices WHERE printing_id = ?1 AND source = 'tcgcsv'
             AND observed_on = '2026-10-12'",
            [COSTCO_LEIA],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(market, 10.38);
}

#[test_id(tisetrt)]
#[test]
fn every_main_set_has_at_least_95_percent_of_its_printings_carrying_a_product_id() {
    let l = loaded();
    let c = Catalog::open_readonly(&l.db).unwrap();
    let cov = check::set_coverage(c.conn()).unwrap();
    for set in MAIN_SETS {
        let s = cov.iter().find(|s| s.set_code == set).unwrap();
        assert!(s.percent() >= 95, "{set}: {s:?}");
    }
    let s = cov.iter().find(|s| s.set_code == "CST").unwrap();
    assert_eq!((s.linked, s.printings), (2, 2));
}

#[test_id(t848vj1)]
#[test]
fn the_coverage_report_names_every_printing_left_without_a_product_id() {
    let l = loaded();
    let c = Catalog::open_readonly(&l.db).unwrap();
    let missing: i64 = c
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM printings p WHERE NOT EXISTS (SELECT 1 FROM printing_source_id s
               WHERE s.printing_id = p.printing_id AND s.source = 'tcgcsv')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let report = check::unmatched(c.conn()).unwrap();
    assert!(missing > 0);
    assert_eq!(report.len() as i64, missing);
    let ids: Vec<String> = rows(
        c.conn(),
        "SELECT printing_id FROM printings p WHERE NOT EXISTS (SELECT 1 FROM printing_source_id s
           WHERE s.printing_id = p.printing_id AND s.source = 'tcgcsv')",
        |r| r.get(0).unwrap(),
    );
    for id in ids {
        assert!(
            report.iter().any(|l| l.contains(&format!("[{id}]"))),
            "{id}"
        );
    }
}

#[test_id(texrb42)]
#[test]
fn a_set_whose_coverage_falls_below_its_floor_fails_the_check() {
    let l = loaded();
    let c = Catalog::open_writer(&l.db).unwrap();
    assert!(
        check::coverage_drops(c.conn()).unwrap().is_empty(),
        "{:?}",
        check::coverage_drops(c.conn()).unwrap()
    );
    c.conn()
        .execute(
            "DELETE FROM printing_source_id WHERE source = 'tcgcsv' AND printing_id IN
               (SELECT printing_id FROM printings WHERE set_code = 'ASH' AND finish = 'Foil')",
            [],
        )
        .unwrap();
    let drops = check::coverage_drops(c.conn()).unwrap();
    assert_eq!(drops.len(), 1, "{drops:?}");
    assert_eq!(
        (drops[0].kind.as_str(), drops[0].key.as_str()),
        ("set_coverage_dropped", "ASH")
    );
    let all = check::run(c.conn(), at(13, 23)).unwrap();
    assert!(all.iter().any(|a| a.kind == "set_coverage_dropped"));
}

#[test_id(tw6o5kr)]
#[test]
fn a_foil_and_a_prestige_listing_are_matched_across_the_group_by_name_and_parenthetical() {
    let l = loaded();
    let c = Catalog::open_readonly(&l.db).unwrap();
    // Leia, Vigilant for Danger in Ashes of the Empire: six printings, each its
    // own TCGplayer product, none of them numbered like the collector number.
    let linked: Vec<(String, String, String)> = rows(
        c.conn(),
        "SELECT p.variant, p.finish, s.source_id FROM printings p
           JOIN printing_source_id s ON s.printing_id = p.printing_id AND s.source = 'tcgcsv'
           JOIN cards c ON c.card_id = p.card_id
          WHERE c.name = 'Leia Organa' AND c.subtitle = 'Vigilant for Danger' AND p.set_code = 'ASH'
          ORDER BY s.source_id",
        |r| (r.get(0).unwrap(), r.get(1).unwrap(), r.get(2).unwrap()),
    );
    let products: Vec<&str> = linked.iter().map(|l| l.2.as_str()).collect();
    assert_eq!(
        products,
        vec!["688989", "703294", "703547", "704230", "704277", "704324"],
        "{linked:?}"
    );
}

fn printing(id: &str, name: &str) -> OfficialPrinting {
    OfficialPrinting {
        printing_id: id.into(),
        set_code: "LAW".into(),
        number: "79".into(),
        variant: "Standard".into(),
        variant_code: "01".into(),
        finish: "Normal".into(),
        name: name.into(),
        subtitle: Some("Locking the Vault".into()),
    }
}

#[test_id(tvez0c8)]
#[test]
fn a_printing_the_rules_cannot_place_is_resolved_by_the_remedial_crosswalk() {
    let groups = BTreeMap::from([(
        1,
        GroupInfo {
            set_code: "LAW".into(),
            kind: GroupKind::Main,
            variants: vec![],
        },
    )]);
    let products = [ProductRecord {
        product_id: 678656,
        group_id: 1,
        name: "K-2S0 - Locking the Vault".into(),
        number: Some("79/264".into()),
    }];
    let printings = [printing("k2so", "K-2SO")];
    let none = BTreeMap::new();

    let j = join(&printings, &products, &groups, &none);
    assert!(j.links.is_empty(), "{:?}", j.links);

    let remedial = [Remedial {
        printing_id: "k2so".into(),
        product_id: 678656,
        source: "manual".into(),
        reason: "TCGplayer spells the name K-2S0".into(),
    }];
    let extra = Extra {
        remedial: &remedial,
        ..Default::default()
    };
    let j = join_with(&printings, &products, &groups, &none, &extra);
    let linked: Vec<(&str, i64)> = j
        .links
        .iter()
        .map(|l| (l.printing_id.as_str(), l.product_id))
        .collect();
    assert_eq!(linked, vec![("k2so", 678656)]);

    // A product tcgcsv stopped listing is an alarm, not a silent miss.
    let stale = [Remedial {
        product_id: 1,
        ..remedial[0].clone()
    }];
    let extra = Extra {
        remedial: &stale,
        ..Default::default()
    };
    let j = join_with(&printings, &products, &groups, &none, &extra);
    assert!(
        j.alarms.iter().any(|a| a.kind == "remedial_stale"),
        "{:?}",
        j.alarms
    );
}

#[test_id(twxhu1n)]
#[test]
fn every_row_of_the_remedial_crosswalk_names_a_source_and_a_reason() {
    let table = dumpstar_swu::crosswalk::remedial_table();
    assert!(!table.is_empty());
    for r in &table {
        assert!(!r.source.is_empty() && !r.reason.is_empty(), "{r:?}");
    }
    let mut ids: Vec<&str> = table.iter().map(|r| r.printing_id.as_str()).collect();
    ids.sort();
    let n = ids.len();
    ids.dedup();
    assert_eq!(ids.len(), n, "a printing is resolved once");
}

/// Production's state after sp-9uiu2z deployed: the catalog was last joined by
/// the old code, nothing upstream has moved since, so no payload applies and
/// no join runs (sp-ogwa3i).
#[test_id(tuylene)]
#[test]
fn a_catalog_joined_by_older_code_is_rejoined_and_repriced_on_the_next_sync() {
    use dumpstar_swu::swu::KEY_TCGCSV_LAST_UPDATED;
    let l = loaded();
    {
        let c = Catalog::open_writer(&l.db).unwrap();
        let triggers = rows(
            c.conn(),
            "SELECT name FROM sqlite_master WHERE type='trigger' AND tbl_name='prices'",
            |r| r.get::<_, String>(0).unwrap(),
        );
        for t in triggers {
            c.conn().execute(&format!("DROP TRIGGER {t}"), []).unwrap();
        }
        for sql in [
            "DELETE FROM printing_source_id WHERE source='tcgcsv' AND printing_id='8379900881'",
            "DELETE FROM prices WHERE printing_id='8379900881'",
            "UPDATE printings SET number='10002' WHERE printing_id='8379900881'",
            "DELETE FROM sync_state WHERE key='crosswalk.rev'",
        ] {
            c.conn().execute(sql, []).unwrap();
        }
    }
    let linked = |db: &PathBuf| -> usize {
        let c = Catalog::open_readonly(db).unwrap();
        rows(
            c.conn(),
            "SELECT 1 FROM printing_source_id WHERE source='tcgcsv' AND source_id='719791'",
            |_| 1,
        )
        .len()
    };
    let sync = |db: &PathBuf| {
        let c = Catalog::open_writer(db).unwrap();
        let tcgcsv = TcgcsvSource {
            http: &recorded(),
            base: "https://tcgcsv.test".into(),
            last_updated: c.sync_state(KEY_TCGCSV_LAST_UPDATED).unwrap(),
        };
        drop(c);
        run_once(&tcgcsv, &l._dir.path().join("raw"), db, at(13, 5)).unwrap();
    };
    // Without the stale-join check, a sync with nothing new changes nothing.
    sync(&l.db);
    assert_eq!(linked(&l.db), 0);

    assert!(
        Catalog::open_writer(&l.db)
            .unwrap()
            .rejoin_if_stale()
            .unwrap()
    );
    assert_eq!(linked(&l.db), 1);
    sync(&l.db);
    let c = Catalog::open_readonly(&l.db).unwrap();
    let market: f64 = c
        .conn()
        .query_row(
            "SELECT market FROM prices WHERE printing_id = '8379900881' AND source = 'tcgcsv'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(market, 10.38);
    drop(c);
    assert!(
        !Catalog::open_writer(&l.db)
            .unwrap()
            .rejoin_if_stale()
            .unwrap()
    );
}

#[test_id(tcppypc)]
#[test]
fn every_unlinked_printing_of_every_set_is_in_the_unmatched_report() {
    let l = loaded();
    let c = Catalog::open_readonly(&l.db).unwrap();
    let left = rows(
        c.conn(),
        "SELECT p.printing_id FROM printings p
         WHERE NOT EXISTS (SELECT 1 FROM printing_source_id s WHERE s.printing_id = p.printing_id AND s.source='tcgcsv')
           AND NOT EXISTS (SELECT 1 FROM alarms a WHERE a.key = p.printing_id)
           AND p.number NOT LIKE 'T%'",
        |r| r.get::<_, String>(0).unwrap(),
    );
    assert!(left.is_empty(), "silently skipped: {left:?}");
}

/// sp-ry48eq: a listed group's number is the official collector number, so
/// the printing of that number joins when the card name agrees.
#[test_id(thmmxwb)]
#[test]
fn a_listed_group_joins_on_its_number_when_the_name_agrees() {
    let off = |set: &str, n: &str, variant: &str, name: &str, sub: &str| OfficialPrinting {
        printing_id: format!("{set}-{n}"),
        set_code: set.into(),
        number: n.into(),
        variant: variant.into(),
        variant_code: "01".into(),
        finish: "Normal".into(),
        name: name.into(),
        subtitle: Some(sub.into()),
    };
    let mut printings = vec![
        off("P26", "240", "SQ Prize Wall", "Maul", "One Last Lesson"),
        off("P26", "252", "SQ Prize Wall", "Maul", "One Last Lesson"),
        off(
            "P26",
            "241",
            "SQ Prize Wall",
            "Fett's Firespray",
            "Settling the Score",
        ),
        off(
            "P26",
            "253",
            "SQ Prize Wall",
            "Fett's Firespray",
            "Settling the Score",
        ),
        off(
            "P26",
            "32",
            "PQ Participation",
            "Fett's Firespray",
            "Settling the Score",
        ),
        off(
            "P26",
            "33",
            "PQ Judge",
            "Fett's Firespray",
            "Settling the Score",
        ),
        off(
            "P26",
            "110",
            "RQ Participation",
            "The Stranger",
            "No Survivors",
        ),
        off("P26", "111", "RQ Judge", "The Stranger", "No Survivors"),
        off("P26", "287", "RQ Top 4", "The Stranger", "No Survivors"),
        off(
            "P26",
            "283",
            "Standard",
            "The Cyborg Mech",
            "Mysterious Threat",
        ),
        off(
            "P26",
            "119",
            "GC Participation",
            "The Mandalorian",
            "Devoted Rescuer",
        ),
        off(
            "P26",
            "191",
            "GC Top 64",
            "The Mandalorian",
            "Devoted Rescuer",
        ),
        off(
            "P26",
            "289",
            "RQ Champion",
            "The Mandalorian",
            "Devoted Rescuer",
        ),
        off("P26", "178", "GC Event Pack", "Wicket", "Yub Nub!"),
        off("P26", "274", "SQ Finalist", "Wicket", "Yub Nub!"),
        off(
            "P26",
            "279",
            "Standard",
            "Paz Vizsla",
            "For a Brighter Future",
        ),
        // Official P25 #94 is sold as tcgcsv "64": joined by name below.
        off("P25", "94", "Standard", "Din Djarin", "Bounty Hunter"),
        // Named in the remedial table: the number pass must leave it alone.
        off("P26", "300", "Standard", "Zed", "Zap"),
    ];
    printings.sort_by(|a, b| a.printing_id.cmp(&b.printing_id));
    let groups = BTreeMap::from([
        (
            24854,
            GroupInfo {
                set_code: "P26".into(),
                kind: GroupKind::Listed,
                variants: vec![],
            },
        ),
        (
            24784,
            GroupInfo {
                set_code: "P26".into(),
                kind: GroupKind::Listed,
                variants: vec![],
            },
        ),
        (
            24487,
            GroupInfo {
                set_code: "P25".into(),
                kind: GroupKind::Listed,
                variants: vec![],
            },
        ),
    ]);
    let product = |id: i64, group: i64, name: &str, number: &str| ProductRecord {
        product_id: id,
        group_id: group,
        name: name.into(),
        number: Some(number.into()),
    };
    let products = [
        product(730361, 24854, "Maul - One Last Lesson", "240"),
        product(730373, 24854, "Maul - One Last Lesson (Foil)", "252"),
        product(
            730362,
            24854,
            "Fett's Firespray - Settling the Score",
            "241",
        ),
        product(
            730374,
            24854,
            "Fett's Firespray - Settling the Score (Foil)",
            "253",
        ),
        product(730403, 24854, "The Stranger - No Survivors", "287"),
        product(730401, 24854, "The Cyborg Mech - Mysterious Threat", "283"),
        product(
            711405,
            24784,
            "Fortress of the Great Mothers (Plastic)",
            "283",
        ),
        product(711407, 24784, "Ancient Henge (Plastic)", "287"),
        product(711412, 24784, "Jedi Temple (Plastic)", "287"),
        product(
            708079,
            24784,
            "The Mandalorian - Devoted Rescuer (Participation)",
            "119",
        ),
        product(
            708150,
            24784,
            "The Mandalorian - Devoted Rescuer (Top 64)",
            "191",
        ),
        product(730405, 24854, "The Mandalorian - Devoted Rescuer", "289"),
        product(708137, 24784, "Wicket - Yub Nub!", "178"),
        product(730395, 24854, "Wicket - Yub Nub!", "274"),
        product(
            730397,
            24854,
            "Paz Vizsla - For a Brighter Future (Foil)",
            "279",
        ),
        product(900001, 24487, "Din Djarin - Bounty Hunter", "64"),
        product(900003, 24487, "Zed - Zap", "300"),
    ];
    let sub_types = BTreeMap::from([
        (730361, vec!["Normal".to_string()]),
        (730362, vec!["Normal".to_string()]),
        (730373, vec!["Foil".to_string()]),
        (730374, vec!["Foil".to_string()]),
        (730401, vec!["Foil".to_string()]),
        (708079, vec!["Foil".to_string()]),
        (730397, vec!["Foil".to_string()]),
    ]);
    let remedial = [Remedial {
        printing_id: "P26-300".into(),
        product_id: 900003,
        source: "manual".into(),
        reason: "sold in the P25 group".into(),
    }];
    let extra = Extra {
        sub_types,
        remedial: &remedial,
    };
    let j = join_with(&printings, &products, &groups, &BTreeMap::new(), &extra);

    let links_of = |product: i64| -> Vec<(&str, &str)> {
        let mut v: Vec<(&str, &str)> = j
            .links
            .iter()
            .filter(|l| l.product_id == product)
            .map(|l| (l.printing_id.as_str(), l.sub_type_name.as_str()))
            .collect();
        v.sort();
        v
    };
    for (product, printing, sub) in [
        (730361, "P26-240", "Normal"),
        (730373, "P26-252", "Foil"),
        (730362, "P26-241", "Normal"),
        (730374, "P26-253", "Foil"),
        (730403, "P26-287", "Normal"),
        (730401, "P26-283", "Foil"),
        (708079, "P26-119", "Foil"),
        (708150, "P26-191", "Foil"),
        (730405, "P26-289", "Normal"),
        (708137, "P26-178", "Normal"),
        (730395, "P26-274", "Normal"),
        (730397, "P26-279", "Foil"),
        (900001, "P25-94", "Normal"),
        (900003, "P26-300", "Normal"),
    ] {
        let got = links_of(product);
        assert_eq!(got[0].0, printing, "{product}");
        // Quoted sub types are taken as they are; an unquoted product reads
        // as Foil only when its listing carries a parenthetical.
        assert_eq!(got[0].1, sub, "{product}");
    }
    assert!(
        j.links
            .iter()
            .all(|l| !(l.product_id == 730401 && l.sub_type_name == "Normal")),
        "730401 linked Normal"
    );
    for id in ["P26-32", "P26-33", "P26-110", "P26-111"] {
        assert!(j.links.iter().all(|l| l.printing_id != id), "{id} linked");
    }
    for kind in [
        "ambiguous_tcgcsv",
        "tcgcsv_without_official",
        "remedial_conflict",
    ] {
        assert!(
            // The Plastic bases have no official printing; the table of
            // accepted alarms passes them.
            j.alarms.iter().all(|a| a.kind != kind
                || ["711405", "711407", "711412"].contains(&a.key.as_str())),
            "{kind}: {:?}",
            j.alarms
        );
    }
}
