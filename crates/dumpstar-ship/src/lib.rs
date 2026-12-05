//! `dumpstar-ship` — the shipper, as dumpstar binds it.
//!
//! The shipper itself (outbox → encrypted Parquet parts in the tenant zone, resumable,
//! gap-detecting; and the zone read-back) is `dumpster-kit-ship`: one implementation, used by
//! every site. What is dumpstar's is here, and it is small: the `DUMPSTAR` names the kit's
//! environment types are built from, the registry and tenant openers a [`ShipContext`] is made
//! of, and the `dumpstar-ship` operator binary over them. The triggers on dumpstar's holdings
//! tables are in `dumpstar-db`'s `schema_user.sql`.
//!
//! Offline, like `dumpstar-lake-derive`: it needs the tenant-zone credentials and the master
//! key, and nothing that serves a request may hold either.

use std::path::Path;

use dumpster_kit_keys::master::KeyEnv;
use dumpster_kit_lake::{LakeEnv, TenantZoneConfig};
use dumpster_kit_ship::{ShipContext, ShipError, Tenant};
use rusqlite::Connection;

pub use dumpster_kit_ship::{run, ship_all, ship_one, zone};

/// The names the lake reads, rooted at `DUMPSTAR`.
pub fn lake_env() -> LakeEnv {
    LakeEnv::new(dumpstar_db::app::app())
}

/// The names key custody reads, rooted at `DUMPSTAR`.
pub fn key_env() -> KeyEnv {
    KeyEnv::new(dumpstar_db::app::app())
}

/// The key-custody registry, opened through the kernel's one opener.
pub fn registry() -> Result<Connection, dumpster_kit_keys::KeyError> {
    dumpster_kit_keys::state::open(dumpstar_db::app::app())
}

/// A tenant as the kit's shipper wants it.
pub fn kit_tenant(t: &dumpstar_db::tenants::Tenant) -> Tenant {
    Tenant {
        user: t.user.clone(),
        path: t.path.clone(),
    }
}

fn open_tenant(path: &Path) -> Result<Connection, ShipError> {
    dumpstar_db::open_user(path).map_err(|e| match e {
        dumpstar_db::DbError::Sqlite(e) => ShipError::Sqlite(e),
        other => ShipError::Tenancy(dumpster_kit_tenancy::TenancyError::Env(other.to_string())),
    })
}

/// Everything `ship_all` / `ship_one` need, bound to dumpstar. The caller owns the borrowed
/// pieces; this only supplies the names and the tenant opener.
pub fn context<'a>(
    keys: &'a KeyEnv,
    zone: &'a dyn dumpster_kit_lake::ObjectStore,
    config: &'a TenantZoneConfig,
    registry: &'a Connection,
) -> ShipContext<'a> {
    let (crash_var, cli) = ShipContext::names(dumpstar_db::app::app());
    ShipContext {
        keys,
        zone,
        config,
        registry,
        open_tenant: &open_tenant,
        crash_var,
        cli,
    }
}

/// The skipped tenants of `report` that are live but have no key state at all.
///
/// A tenant with a registry row and no `tenant_key` row is a tenant nothing ever
/// registered; the shipper skips it and, unless every tenant is skipped, calls
/// the run partial. That is a fault of the box, not of the tenant, so the run
/// fails on it. A revoked tenant has a (tombstoned) row and is not named here.
pub fn unkeyed_skips(
    report: &dumpster_kit_ship::run::Report,
    registry: &Connection,
) -> Vec<String> {
    report
        .skipped()
        .into_iter()
        .filter(|(id, _)| matches!(dumpster_kit_keys::state::find(registry, id), Ok(None)))
        .map(|(id, _)| id.to_string())
        .collect()
}

/// Nights of margin a holding keeps before the zone's expiry could take it: a refresh that
/// fails for a month still leaves the zone whole.
pub const REFRESH_MARGIN_DAYS: u32 = 30;

/// A holding whose newest event in the zone is older than this is re-emitted. Derived from the
/// zone's own retention, never spelled as a second number (sp-60m8yh).
pub const REFRESH_AGE_DAYS: u32 = dumpster_kit_lake::tenant::RETENTION_DAYS - REFRESH_MARGIN_DAYS;

/// What the refresh did for one tenant.
#[derive(Debug)]
pub struct Refreshed {
    pub database_id: String,
    pub handle: String,
    /// Holdings re-emitted into the outbox, or why the tenant could not be refreshed.
    pub events: Result<usize, String>,
}

impl Refreshed {
    /// The line the night's output carries for this tenant.
    pub fn line(&self) -> String {
        match &self.events {
            Ok(n) => format!(
                "    refresh {}: {n} holding(s) re-emitted (older than {REFRESH_AGE_DAYS} days)",
                self.handle
            ),
            Err(why) => format!("    refresh {}: FAILED — {why}", self.handle),
        }
    }
}

/// Re-emit, for each tenant, every holding whose newest event is older than
/// [`REFRESH_AGE_DAYS`] as of `now`. The events are ordinary outbox rows, so the shipment that
/// follows carries them into the zone that same night.
///
/// A tenant with no database on this box is skipped silently here — the shipper names it.
pub fn refresh_all(
    tenants: &[dumpstar_db::tenants::Tenant],
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<Refreshed> {
    const FORMAT: &str = "%Y-%m-%dT%H:%M:%S%.3fZ";
    let scope = dumpstar_db::outbox::Scope::Stale {
        before: (now - chrono::Duration::days(REFRESH_AGE_DAYS.into()))
            .format(FORMAT)
            .to_string(),
        at: now.format(FORMAT).to_string(),
    };
    tenants
        .iter()
        .filter(|t| t.path.exists())
        .map(|t| Refreshed {
            database_id: t.user.database_id.clone(),
            handle: t.user.handle.clone(),
            events: (|| {
                let mut conn = dumpstar_db::open_user(&t.path).map_err(|e| e.to_string())?;
                dumpstar_db::outbox::emit(&mut conn, &scope, false)
                    .map(|e| e.events)
                    .map_err(|e| e.to_string())
            })(),
        })
        .collect()
}

/// The exit status of `dumpstar-ship holdings` when a tenant was REFUSED because holdings
/// staged by the previous read are gone from the zone with no delete event to account for them
/// (sp-5lkx6y, ported from pokedumpster sp-t1npvi). `deploy/ship.sh` pages on it; a skip alone
/// is exit 2 and does not page.
pub const EXIT_VANISHED: i32 = 4;

/// A tenant refused by the read-back: staged holdings vanished without a deletion.
#[derive(Debug)]
pub struct VanishedHoldings {
    pub handle: String,
    pub database_id: String,
    /// Source table -> how many of the previous read's rows are gone and unexplained.
    pub per_source: std::collections::BTreeMap<String, usize>,
}

impl std::fmt::Display for VanishedHoldings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = |t: &str| self.per_source.get(t).copied().unwrap_or(0);
        write!(
            f,
            "VANISHED {}: {} card(s) and {} sealed lot(s) staged by the previous read are gone \
             from the zone with no deletion event shipped since. Refused; the staged tables \
             are left as the previous read wrote them. If the zone lost parts, repair with: \
             dumpstar outbox emit --all --tenant {}",
            self.database_id,
            n("collection"),
            n("sealed_collection"),
            self.handle
        )
    }
}

impl std::error::Error for VanishedHoldings {}

/// The exit status of a read-back over `tenants` tenants, `skipped` of which failed and
/// `vanished` of which were refused for vanished holdings. Vanished outranks the rest: it is
/// the one that must page, and the others are in the journal either way.
pub fn readback_exit_code(tenants: usize, skipped: usize, vanished: usize) -> i32 {
    use dumpster_kit_ship::run::Outcome;
    if vanished > 0 {
        EXIT_VANISHED
    } else if skipped == 0 {
        Outcome::Clean.code()
    } else if skipped == tenants {
        Outcome::Failed.code()
    } else {
        Outcome::Partial.code()
    }
}

/// Which of the previous read's staged rows are missing from `holdings` and not explained by a
/// delete event after that read. Empty on a first read (no run row).
fn vanished_rows(
    conn: &Connection,
    source: &dyn dumpster_kit_lake::ObjectSource,
    config: &TenantZoneConfig,
    key: &dumpster_kit_keys::TenantKey,
    database_id: &str,
    holdings: &dumpster_kit_ship::ZoneHoldings,
) -> anyhow::Result<std::collections::BTreeMap<String, usize>> {
    use rusqlite::OptionalExtension;
    use std::collections::{BTreeMap, BTreeSet};
    let previous_max: Option<i64> = conn
        .query_row(
            &format!(
                "SELECT max_seq FROM {} WHERE dataset = 'holdings'",
                dumpstar_db::outbox::ZONE_HOLDINGS_RUN_TABLE
            ),
            [],
            |r| r.get(0),
        )
        .optional()?;
    let Some(previous_max) = previous_max else {
        return Ok(BTreeMap::new());
    };

    let mut missing: BTreeSet<(String, i64)> = BTreeSet::new();
    for (table, staging) in dumpstar_db::outbox::ZONE_SOURCES {
        let exists: bool = conn.query_row(
            "SELECT count(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [staging],
            |r| r.get(0),
        )?;
        if !exists {
            continue;
        }
        let mut stmt = conn.prepare(&format!("SELECT id FROM {staging}"))?;
        for id in stmt.query_map([], |r| r.get::<_, i64>(0))? {
            let pair = ((*table).to_string(), id?);
            if !holdings.rows.contains_key(&pair) {
                missing.insert(pair);
            }
        }
    }
    if missing.is_empty() {
        return Ok(BTreeMap::new());
    }

    for pair in deleted_after(source, config, key, database_id, previous_max)? {
        missing.remove(&pair);
    }
    let mut per_source = BTreeMap::new();
    for (table, _) in missing {
        *per_source.entry(table).or_insert(0) += 1;
    }
    Ok(per_source)
}

/// The `(source_table, row_id)` pairs with a delete event whose `seq` is after `after`.
/// Parts that end at or before `after` cannot carry one and are not opened.
fn deleted_after(
    source: &dyn dumpster_kit_lake::ObjectSource,
    config: &TenantZoneConfig,
    key: &dumpster_kit_keys::TenantKey,
    database_id: &str,
    after: i64,
) -> anyhow::Result<std::collections::BTreeSet<(String, i64)>> {
    use dumpster_kit_ship::{cipher, encode};
    let prefix = config.rooted(dumpster_kit_lake::dataset_prefix(
        database_id,
        dumpster_kit_lake::TenantDataset::Holdings,
    )?);
    let mut out = std::collections::BTreeSet::new();
    for object_key in source.list_keys(&prefix)? {
        if !object_key.ends_with(dumpster_kit_lake::PART_SUFFIX) {
            continue;
        }
        // `part-seq-<from>-<to>.parquet.enc`
        let ends_at = object_key
            .rsplit('/')
            .next()
            .and_then(|f| f.strip_prefix("part-seq-"))
            .and_then(|f| f.split('.').next())
            .and_then(|f| f.rsplit('-').next())
            .and_then(|to| to.parse::<i64>().ok());
        if ends_at.is_some_and(|to| to <= after) {
            continue;
        }
        let sealed = source.get(&object_key)?;
        for e in encode::decode(cipher::open(key, &object_key, &sealed)?)? {
            if e.op == "delete" && e.seq > after {
                out.insert((e.source_table, e.row_id));
            }
        }
    }
    Ok(out)
}

/// One tenant's read-back: read the zone, refuse if staged holdings vanished without a
/// delete event, else stage. `Ok(None)` is a deliberate revocation, which is not a failure.
/// A refusal is a [`VanishedHoldings`] inside the error and writes nothing.
pub fn read_back_one(
    source: &dyn dumpster_kit_lake::ObjectSource,
    config: &TenantZoneConfig,
    registry: &Connection,
    tenant: &dumpstar_db::tenants::Tenant,
    read_at: &str,
) -> anyhow::Result<Option<dumpster_kit_ship::ZoneHoldings>> {
    let id = &tenant.user.database_id;
    // The key first, before the database is opened — the same order the shipper uses, and for
    // the same reason: a tenant whose holdings we have undertaken not to hold is not one to go
    // looking for.
    let key = match dumpster_kit_keys::tenant_key(&key_env(), registry, id) {
        Ok(key) => key,
        Err(e) if e.is_deliberate_revocation() => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    anyhow::ensure!(
        tenant.path.exists(),
        "no database at {} for {id}",
        tenant.path.display()
    );

    let holdings = zone::read(source, config, &key, id, dumpstar_db::outbox::ZONE_SOURCES)?;
    // Named, not merely counted (pd-bbv7): a source the zone carries and this reader has no
    // staging table for is a holding nothing values, every night.
    for (table, count) in &holdings.declined {
        eprintln!(
            "    {id}: {count} event(s) from `{table}` were not materialised — this reader \
             has no staging table for it, so nothing values those holdings"
        );
    }
    let conn = dumpstar_db::open_user(&tenant.path)?;
    let per_source = vanished_rows(&conn, source, config, &key, id, &holdings)?;
    if !per_source.is_empty() {
        return Err(VanishedHoldings {
            handle: tenant.user.handle.clone(),
            database_id: id.clone(),
            per_source,
        }
        .into());
    }
    zone::materialize(&conn, &holdings, dumpstar_db::outbox::ZONE_SOURCES, read_at)?;
    Ok(Some(holdings))
}
