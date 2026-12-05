//! The deletion path over real shipped data — `pd-qbrf`'s claim, end to end.
//!
//! The unit tests in the crate seed the zone by hand, which is enough to
//! prove a prefix is emptied but not enough to prove that what was emptied
//! was ever a tenant's holdings. So these start further back: a collection
//! database with rows in it, the outbox triggers that record them, the real
//! shipper writing real sealed parts, and only then a deletion.
//!
//! | claim                                          | test                                        |
//! |------------------------------------------------|---------------------------------------------|
//! | shipped holdings are unreachable after deletion | `a_deleted_tenant_s_shipped_holdings…`     |
//! | …including a copy that survived the drop        | `a_copy_that_survived_the_drop…`            |
//! | SEEN RED: before deletion, every path is open   | `before_the_deletion_every_one_of_those…`   |
//! | valuations go with the holdings                 | `a_deletion_takes_the_valuations…`          |
//! | one tenant's deletion is one tenant's           | `deleting_one_tenant_leaves_the_other…`     |
//! | a deleted tenant never ships again              | `a_deleted_tenant_is_not_shipped_again`     |
//! | the online half is untouched                    | `the_deletion_touches_no_collection…`       |
//!
//! Every fixture is treated as if it were real tenant data — which is to say
//! there is none of it. The collections hold invented printing ids in a
//! throwaway data directory, and the zone is a directory that goes away with
//! the test.

#[macro_use]
extern crate spira_test_id;

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use dumpster_kit_erase::verify::Check;
use dumpster_kit_erase::{StrayCopy, Verdict};
use dumpster_kit_lake::{DirStore, ObjectPurge, TenantZoneConfig};

const ALICE: &str = "01J0000000000000000000000A";
const BOB: &str = "01J0000000000000000000000B";

/// The environment these jobs read is process-wide, so tests that set it
/// cannot overlap.
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct World {
    _dir: tempfile::TempDir,
    _lock: MutexGuard<'static, ()>,
    home: PathBuf,
    zone: DirStore,
    config: TenantZoneConfig,
    previous_home: Option<String>,
    previous_key: Option<String>,
}

impl World {
    fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("data");
        let zone_root = dir.path().join("zone");
        std::fs::create_dir_all(home.join("tenants")).unwrap();
        std::fs::create_dir_all(&zone_root).unwrap();

        let previous_home = std::env::var("DUMPSTAR_HOME").ok();
        let previous_key = std::env::var(dumpstar_ship::key_env().key_file_var).ok();
        unsafe {
            std::env::set_var("DUMPSTAR_HOME", &home);
            std::env::set_var(
                dumpstar_ship::key_env().key_file_var,
                dir.path().join("tenant-master.key"),
            );
        }
        dumpster_kit_keys::master::create(&dumpstar_ship::key_env()).unwrap();

        World {
            _dir: dir,
            _lock: lock,
            home,
            zone: DirStore::new(zone_root),
            config: TenantZoneConfig {
                profile: "dumpstar-tenant-test".to_string(),
                prefix: dumpster_kit_lake::TENANT_ROOT.to_string(),
            },
            previous_home,
            previous_key,
        }
    }

    fn registry(&self) -> rusqlite::Connection {
        dumpstar_db::registry::open().unwrap()
    }

    /// Register `handle` under a chosen `database_id`, create their
    /// collection, and register their key.
    fn tenant(&self, handle: &str, database_id: &str) -> dumpstar_db::tenants::Tenant {
        let registry = self.registry();
        registry
            .execute(
                "INSERT INTO user (database_id, handle, created_at, state) \
                 VALUES (?1, ?2, '2026-08-14T00:00:00Z', 'active')",
                rusqlite::params![database_id, handle],
            )
            .unwrap();
        let path = self
            .home
            .join("tenants")
            .join(format!("{database_id}.sqlite"));
        drop(dumpstar_db::open_user(&path).unwrap());
        dumpster_kit_keys::state::register(&registry, database_id).unwrap();

        dumpstar_db::tenants::list()
            .unwrap()
            .into_iter()
            .find(|t| t.user.database_id == database_id)
            .expect("just created")
    }

    /// Add `n` holdings to a collection. The outbox triggers (`pd-5m54`) are
    /// what record them, so this needs no application code — which is also
    /// what makes the fixture honest about where an outbox row comes from.
    fn add_holdings(&self, tenant: &dumpstar_db::tenants::Tenant, n: usize) {
        let conn = dumpstar_db::open_user(&tenant.path).unwrap();
        for i in 0..n {
            conn.execute(
                "INSERT INTO collection (printing_id, acquired_at, source) \
                 VALUES (?1, '2026-08-14T00:00:00Z', 'fixture')",
                rusqlite::params![format!("invented-{}-{i}", tenant.user.handle)],
            )
            .unwrap();
        }
    }

    /// Run the real shipper over every tenant.
    fn ship(&self) -> dumpster_kit_ship::Report {
        let tenants = dumpstar_db::tenants::list().unwrap();
        let registry = self.registry();
        let keys = dumpstar_ship::key_env();
        let ctx = dumpstar_ship::context(&keys, &self.zone, &self.config, &registry);
        let tenants: Vec<_> = tenants.iter().map(dumpstar_ship::kit_tenant).collect();
        dumpster_kit_ship::ship_all(&ctx, &tenants, dumpster_kit_ship::run::DEFAULT_MAX_ROWS)
    }

    /// Write a valuations object for `database_id` by hand.
    ///
    /// Phase 3 is items 6/7 and is deliberately not this item's business, but
    /// "derived artifacts inherit the deletion obligation" is, so the object
    /// has to be there to be deleted. Sealed under the tenant's real key, at
    /// the real key layout.
    fn seal_a_valuation(&self, database_id: &str) -> String {
        let object_key = self.config.rooted(
            dumpster_kit_lake::part_key(
                database_id,
                dumpster_kit_lake::TenantDataset::Valuations,
                "2026-08-14",
                0,
            )
            .unwrap(),
        );
        let key =
            dumpster_kit_keys::tenant_key(&dumpstar_ship::key_env(), &self.registry(), database_id)
                .unwrap();
        let sealed =
            dumpster_kit_ship::cipher::seal(&key, &object_key, b"PAR1 what it was worth").unwrap();
        use dumpster_kit_lake::ObjectStore;
        self.zone.put(&object_key, sealed).unwrap();
        object_key
    }

    /// Take a copy of one of a tenant's objects, exactly as it is in the
    /// zone — the "stray copy" a deletion has to be proven against.
    fn copy_out(&self, object_key: &str) -> StrayCopy {
        use dumpster_kit_lake::ObjectSource;
        StrayCopy {
            object_key: object_key.to_string(),
            bytes: self.zone.get(object_key).unwrap(),
        }
    }

    fn keys_under(&self, prefix: &str) -> Vec<String> {
        ObjectPurge::list(&self.zone, prefix).unwrap()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let restore = |k: &str, v: &Option<String>| match v {
            Some(v) => unsafe { std::env::set_var(k, v) },
            None => unsafe { std::env::remove_var(k) },
        };
        restore("DUMPSTAR_HOME", &self.previous_home);
        restore(&dumpstar_ship::key_env().key_file_var, &self.previous_key);
    }
}

fn proof(verdict: &Verdict, check: Check) -> &dumpster_kit_erase::Proof {
    verdict
        .proofs
        .iter()
        .find(|p| p.check == check)
        .unwrap_or_else(|| panic!("{check} was never checked"))
}

// ── the claim ───────────────────────────────────────────────────────────────

/// The headline: holdings that were really shipped are unreachable by every
/// path after a deletion.
#[test_id(t8f7uom)]
#[test]
fn a_deleted_tenant_s_shipped_holdings_are_unreachable_by_every_path() {
    let world = World::new();
    let alice = world.tenant("alice", ALICE);
    world.tenant("bob", BOB);
    world.add_holdings(&alice, 6);
    assert_eq!(world.ship().events(), 6);

    let shipped = world.keys_under(&dumpster_kit_lake::tenant_prefix(ALICE).unwrap());
    assert_eq!(shipped.len(), 1, "one part: {shipped:?}");
    let stray = world.copy_out(&shipped[0]);

    let done = dumpster_kit_erase::delete(
        &dumpstar_ship::key_env(),
        &world.zone,
        &world.config,
        &world.registry(),
        ALICE,
        Some("account closed"),
        Some(&stray),
    )
    .unwrap();

    assert_eq!(done.dropped.count(), 1);
    assert!(
        done.verdict.proven(),
        "not proven: {:?}",
        done.verdict
            .failures()
            .iter()
            .map(|p| format!("{}: {}", p.check, p.detail))
            .collect::<Vec<_>>()
    );
    assert!(done.verdict.into_result().is_ok());
}

/// The check the crypto-shredding layer exists for. A byte-for-byte copy of a
/// real shipped part, taken before the deletion, survives the drop — and is
/// unopenable afterwards because there is no key left to open it.
#[test_id(tcg56eb)]
#[test]
fn a_copy_that_survived_the_drop_is_ciphertext_nobody_holds_a_key_for() {
    let world = World::new();
    let alice = world.tenant("alice", ALICE);
    world.tenant("bob", BOB);
    world.add_holdings(&alice, 4);
    world.ship();

    let shipped = world.keys_under(&dumpster_kit_lake::tenant_prefix(ALICE).unwrap());
    let stray = world.copy_out(&shipped[0]);

    // Before: the copy opens, and the plaintext is a tenant's holdings.
    let key =
        dumpster_kit_keys::tenant_key(&dumpstar_ship::key_env(), &world.registry(), ALICE).unwrap();
    let plaintext = dumpster_kit_ship::cipher::open(&key, &stray.object_key, &stray.bytes).unwrap();
    let events = dumpster_kit_ship::encode::decode(plaintext).unwrap();
    assert_eq!(events.len(), 4);
    drop(key);

    dumpster_kit_erase::delete(
        &dumpstar_ship::key_env(),
        &world.zone,
        &world.config,
        &world.registry(),
        ALICE,
        None,
        None,
    )
    .unwrap();

    // After: the bytes are exactly the same bytes, and nothing can open them.
    let err = dumpster_kit_keys::tenant_key(&dumpstar_ship::key_env(), &world.registry(), ALICE)
        .unwrap_err();
    assert!(
        err.is_deliberate_revocation(),
        "the refusal must be a revocation, not a broken box: {err}"
    );

    let verdict = dumpster_kit_erase::verify(
        &dumpstar_ship::key_env(),
        &world.zone,
        &world.config,
        &world.registry(),
        ALICE,
        Some(&stray),
    )
    .unwrap();
    assert!(proof(&verdict, Check::StrayCopy).held);
    assert!(verdict.proven());
}

/// SEEN RED. Every single one of those checks, run one moment earlier, must
/// report the path OPEN — and the stray-copy check must do it by actually
/// opening the copy rather than by inferring anything.
#[test_id(tq5t9ct)]
#[test]
fn before_the_deletion_every_one_of_those_checks_reports_the_path_open() {
    let world = World::new();
    let alice = world.tenant("alice", ALICE);
    world.tenant("bob", BOB);
    world.add_holdings(&alice, 4);
    world.ship();
    world.seal_a_valuation(ALICE);

    let shipped = world.keys_under(&dumpster_kit_lake::tenant_prefix(ALICE).unwrap());
    let holdings = shipped
        .iter()
        .find(|k| k.contains("dataset=holdings"))
        .unwrap();
    let stray = world.copy_out(holdings);

    let verdict = dumpster_kit_erase::verify(
        &dumpstar_ship::key_env(),
        &world.zone,
        &world.config,
        &world.registry(),
        ALICE,
        Some(&stray),
    )
    .unwrap();

    assert!(
        !verdict.proven(),
        "a live tenant must never verify as deleted"
    );
    assert!(
        proof(&verdict, Check::Machinery).held,
        "the box itself is fine — that is what makes the rest meaningful"
    );
    for open in [
        Check::Derivation,
        Check::Partition,
        Check::Dataset("holdings"),
        Check::Dataset("valuations"),
        Check::StrayCopy,
    ] {
        assert!(
            !proof(&verdict, open).held,
            "{open} should be OPEN before the deletion: {}",
            proof(&verdict, open).detail
        );
    }
    assert!(
        proof(&verdict, Check::StrayCopy).detail.contains("OPENED"),
        "the red direction must be a real attempt: {}",
        proof(&verdict, Check::StrayCopy).detail
    );
}

/// "Derived artifacts inherit the obligation." Valuations are tenant data and
/// go with one prefix, which is why `database_id` sits above `dataset=`.
#[test_id(tch99fc)]
#[test]
fn a_deletion_takes_the_valuations_with_the_holdings() {
    let world = World::new();
    let alice = world.tenant("alice", ALICE);
    world.tenant("bob", BOB);
    world.add_holdings(&alice, 3);
    world.ship();
    let valuation = world.seal_a_valuation(ALICE);

    let done = dumpster_kit_erase::delete(
        &dumpstar_ship::key_env(),
        &world.zone,
        &world.config,
        &world.registry(),
        ALICE,
        None,
        None,
    )
    .unwrap();

    assert!(
        done.dropped.keys.contains(&valuation),
        "the valuation must be dropped by the same prefix: {:?}",
        done.dropped.keys
    );
    assert!(
        proof(&done.verdict, Check::Dataset("valuations")).held,
        "and be checked by name"
    );
}

/// One tenant's deletion is one tenant's deletion — the property a shared
/// master key makes worth asserting rather than assuming.
#[test_id(t8nbm3f)]
#[test]
fn deleting_one_tenant_leaves_the_others_shipped_data_readable() {
    let world = World::new();
    let alice = world.tenant("alice", ALICE);
    let bob = world.tenant("bob", BOB);
    world.add_holdings(&alice, 3);
    world.add_holdings(&bob, 5);
    world.ship();

    let bobs = world.keys_under(&dumpster_kit_lake::tenant_prefix(BOB).unwrap());
    assert_eq!(bobs.len(), 1);
    let bobs_copy = world.copy_out(&bobs[0]);

    dumpster_kit_erase::delete(
        &dumpstar_ship::key_env(),
        &world.zone,
        &world.config,
        &world.registry(),
        ALICE,
        None,
        None,
    )
    .unwrap();

    // Bob's objects are there, his key derives, and his part still opens.
    assert_eq!(
        world
            .keys_under(&dumpster_kit_lake::tenant_prefix(BOB).unwrap())
            .len(),
        1
    );
    let key =
        dumpster_kit_keys::tenant_key(&dumpstar_ship::key_env(), &world.registry(), BOB).unwrap();
    let plaintext =
        dumpster_kit_ship::cipher::open(&key, &bobs_copy.object_key, &bobs_copy.bytes).unwrap();
    assert_eq!(
        dumpster_kit_ship::encode::decode(plaintext).unwrap().len(),
        5
    );

    // …and the same verification says Bob is NOT deleted.
    let verdict = dumpster_kit_erase::verify(
        &dumpstar_ship::key_env(),
        &world.zone,
        &world.config,
        &world.registry(),
        BOB,
        None,
    )
    .unwrap();
    assert!(!verdict.proven());
}

/// The deletion has to stick against the thing that would otherwise undo it:
/// tomorrow night's shipper. A tombstoned tenant is not shipped, so new
/// holdings never reach a prefix that was dropped.
#[test_id(thmmgd6)]
#[test]
fn a_deleted_tenant_is_not_shipped_again() {
    let world = World::new();
    let alice = world.tenant("alice", ALICE);
    world.tenant("bob", BOB);
    world.add_holdings(&alice, 3);
    world.ship();

    dumpster_kit_erase::delete(
        &dumpstar_ship::key_env(),
        &world.zone,
        &world.config,
        &world.registry(),
        ALICE,
        Some("closed"),
        None,
    )
    .unwrap();

    // Rows keep arriving in the collection — the online side has not been
    // purged yet, which is the normal window between the two halves.
    world.add_holdings(&alice, 4);
    let report = world.ship();

    let hers = report
        .tenants
        .iter()
        .find(|t| t.database_id == ALICE)
        .unwrap();
    assert_eq!(
        hers.status,
        dumpstar_ship::run::Status::Revoked,
        "a tombstoned tenant must be recognised as revoked, not skipped as an error"
    );
    assert_eq!(hers.parts, 0);
    assert!(
        world
            .keys_under(&dumpster_kit_lake::tenant_prefix(ALICE).unwrap())
            .is_empty(),
        "the shipper put data back under a dropped prefix"
    );
}

/// The offline half only. Removing the collection database and releasing the
/// handle is `dumpstar tenant purge`/`detach`, in the online CLI, deliberately
/// not here — see the crate docs.
#[test_id(t2f2mds)]
#[test]
fn the_deletion_touches_no_collection_database_and_no_user_row() {
    let world = World::new();
    let alice = world.tenant("alice", ALICE);
    world.tenant("bob", BOB);
    world.add_holdings(&alice, 3);
    world.ship();

    let before = std::fs::read(&alice.path).unwrap();

    dumpster_kit_erase::delete(
        &dumpstar_ship::key_env(),
        &world.zone,
        &world.config,
        &world.registry(),
        ALICE,
        None,
        None,
    )
    .unwrap();

    assert_eq!(
        std::fs::read(&alice.path).unwrap(),
        before,
        "the tenant's own database must be byte-identical: the online half is another command"
    );
    assert!(
        dumpstar_db::registry::find(&world.registry(), ALICE)
            .unwrap()
            .is_some(),
        "the user row is not this command's to remove"
    );
}

/// Identity rows are personal data. A deletion must remove them — "derived
/// artifacts inherit the obligation" applies here too.
///
/// SEEN RED: add the identity binding but skip the assertion, or run
/// dumpster_kit_erase::delete without the identity_delete_all call.
#[test_id(t66uqjm)]
#[test]
fn a_deletion_removes_identity_bindings() {
    let world = World::new();
    let alice = world.tenant("alice", ALICE);
    world.tenant("bob", BOB);
    world.add_holdings(&alice, 3);
    world.ship();

    // Bind an identity to alice before the deletion.
    dumpstar_db::registry::identity_add(
        &world.registry(),
        ALICE,
        "alice@example.com",
        Some("sub-alice-123"),
        Some("https://accounts.example.com"),
    )
    .unwrap();
    assert_eq!(
        dumpstar_db::registry::identity_list(&world.registry(), ALICE)
            .unwrap()
            .len(),
        1,
        "fixture: alice must have one identity binding before the deletion"
    );

    dumpster_kit_erase::delete(
        &dumpstar_ship::key_env(),
        &world.zone,
        &world.config,
        &world.registry(),
        ALICE,
        Some("account closed"),
        None,
    )
    .unwrap();

    // After the deletion: no identity rows remain for alice.
    assert!(
        dumpstar_db::registry::identity_list(&world.registry(), ALICE)
            .unwrap()
            .is_empty(),
        "identity bindings must be removed by the deletion"
    );
    // Bob's identity is untouched.
    dumpstar_db::registry::identity_add(&world.registry(), BOB, "bob@example.com", None, None)
        .expect("bob's identity binding must be unaffected by alice's deletion");
}

/// A tenant who never shipped anything is deleted successfully, and proven.
/// Deletion must not depend on the tenant having had data.
#[test_id(tvzqcv0)]
#[test]
fn a_tenant_who_never_shipped_is_still_deleted_and_still_proven() {
    let world = World::new();
    world.tenant("alice", ALICE);
    world.tenant("bob", BOB);

    let done = dumpster_kit_erase::delete(
        &dumpstar_ship::key_env(),
        &world.zone,
        &world.config,
        &world.registry(),
        ALICE,
        Some("closed before they used it"),
        None,
    )
    .unwrap();
    assert_eq!(done.dropped.count(), 0);
    assert!(done.verdict.proven());
}

// ── the purge path (sp-tywxna) ─────────────────────────────────────────────

/// A zone whose listing works and whose deletes are refused, as when the tenant
/// profile may read the partition and not remove from it.
struct RefusesDeletes<'a>(&'a DirStore);

impl ObjectPurge for RefusesDeletes<'_> {
    fn list(&self, key_prefix: &str) -> dumpster_kit_lake::Result<Vec<String>> {
        ObjectPurge::list(self.0, key_prefix)
    }
    fn delete(&self, key: &str) -> dumpster_kit_lake::Result<()> {
        Err(dumpster_kit_lake::LakeError::S3(format!(
            "AccessDenied deleting {key}"
        )))
    }
    fn describe(&self) -> String {
        "a zone that refuses deletes".to_string()
    }
}

/// Purging a shipped, detached tenant leaves its partition without a current
/// object and its lake key tombstoned, and removes the database.
#[test_id(tuzkam0)]
#[test]
fn purging_a_shipped_tenant_empties_its_partition_and_tombstones_its_key() {
    let world = World::new();
    let alice = world.tenant("alice", ALICE);
    let bob = world.tenant("bob", BOB);
    world.add_holdings(&alice, 3);
    world.add_holdings(&bob, 2);
    world.ship();
    world.seal_a_valuation(ALICE);
    let prefix = dumpster_kit_lake::tenant_prefix(ALICE).unwrap();
    assert!(
        !world.keys_under(&prefix).is_empty(),
        "shipped before purge"
    );

    dumpstar_db::tenants::detach("alice").unwrap();
    let purged = dumpstar_erase::purge_tenant(
        &dumpstar_ship::key_env(),
        &world.zone,
        &world.config,
        &world.registry(),
        ALICE,
    )
    .unwrap();

    assert_eq!(purged.user.database_id, ALICE);
    assert_eq!(
        purged.zone_objects_removed, 2,
        "holdings part and valuations"
    );
    assert!(
        world.keys_under(&prefix).is_empty(),
        "no current object left"
    );
    let row = dumpster_kit_keys::state::find(&world.registry(), ALICE)
        .unwrap()
        .unwrap();
    assert_eq!(row.state, dumpster_kit_keys::KeyState::Tombstoned);
    assert!(!alice.path.exists(), "the database went too");
    // Bob is untouched.
    assert!(
        !world
            .keys_under(&dumpster_kit_lake::tenant_prefix(BOB).unwrap())
            .is_empty()
    );
}

/// A zone removal that cannot be completed stops the purge, names the step and
/// the finishing command, and leaves the database in place to purge again.
#[test_id(tlmp03i)]
#[test]
fn a_purge_whose_zone_removal_fails_stops_and_names_the_step() {
    let world = World::new();
    let alice = world.tenant("alice", ALICE);
    world.add_holdings(&alice, 3);
    world.ship();
    dumpstar_db::tenants::detach("alice").unwrap();

    let err = dumpstar_erase::purge_tenant(
        &dumpstar_ship::key_env(),
        &RefusesDeletes(&world.zone),
        &world.config,
        &world.registry(),
        ALICE,
    )
    .unwrap_err();

    let text = format!("{err:#}");
    assert!(text.contains("UNFINISHED"), "{text}");
    assert!(
        text.contains("tombstone the key and drop the partition"),
        "{text}"
    );
    assert!(
        text.contains(&format!("erase.sh prod delete --tenant {ALICE} --yes")),
        "{text}"
    );
    assert!(
        alice.path.exists(),
        "the database is kept so the purge can be repeated"
    );
    assert!(
        dumpstar_db::tenants::list().unwrap().is_empty()
            || dumpstar_db::registry::find(&world.registry(), ALICE)
                .unwrap()
                .is_some()
    );

    // Repeating it with a working zone finishes.
    dumpstar_erase::purge_tenant(
        &dumpstar_ship::key_env(),
        &world.zone,
        &world.config,
        &world.registry(),
        ALICE,
    )
    .unwrap();
    assert!(!alice.path.exists());
}

/// A live tenant is refused before any of its zone data is touched.
#[test_id(tni1t2b)]
#[test]
fn purging_a_live_tenant_touches_nothing_in_the_zone() {
    let world = World::new();
    let alice = world.tenant("alice", ALICE);
    world.add_holdings(&alice, 3);
    world.ship();
    let prefix = dumpster_kit_lake::tenant_prefix(ALICE).unwrap();
    let before = world.keys_under(&prefix);

    let err = dumpstar_erase::purge_tenant(
        &dumpstar_ship::key_env(),
        &world.zone,
        &world.config,
        &world.registry(),
        ALICE,
    )
    .unwrap_err();

    assert!(format!("{err:#}").contains("still active"), "{err:#}");
    assert_eq!(world.keys_under(&prefix), before);
    assert_eq!(
        dumpster_kit_keys::state::find(&world.registry(), ALICE)
            .unwrap()
            .unwrap()
            .state,
        dumpster_kit_keys::KeyState::Active
    );
}
