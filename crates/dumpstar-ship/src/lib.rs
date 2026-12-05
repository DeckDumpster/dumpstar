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
