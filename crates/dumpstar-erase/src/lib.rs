//! The zone half of `dumpstar tenant purge` (sp-tywxna).
//!
//! A tenant's holdings and valuations stay in the tenant zone for as long as the
//! tenant exists: no lifecycle rule expires a current object under `tenant/`.
//! So removing a tenant has to remove its zone data itself, and "removed" has to
//! be shown, not assumed. [`purge_tenant`] does the zone half first — tombstone
//! the lake key, drop the partition, prove it, exactly as `dumpstar-erase delete`
//! does — and only then the online half (`dumpstar_db::tenants::purge`). A zone
//! step that cannot be proven stops the purge with [`ZoneUnfinished`], which names
//! the step and the command that finishes it; the tenant is still registered and
//! detached, so the purge can simply be run again (every step is idempotent).

use std::fmt;

use dumpster_kit_erase::Deletion;
use dumpster_kit_keys::master::KeyEnv;
use dumpster_kit_lake::{ObjectPurge, TenantZoneConfig};
use rusqlite::Connection;

/// The zone removal did not finish, and where it stopped.
#[derive(Debug)]
pub struct ZoneUnfinished {
    pub database_id: String,
    /// What was being done: `open the tenant zone`, `tombstone the key and drop
    /// the partition`, or `verify the deletion`.
    pub step: &'static str,
    pub detail: String,
}

impl ZoneUnfinished {
    /// The command that finishes the removal by hand.
    pub fn finish_command(&self) -> String {
        format!(
            "bash deploy/erase.sh prod delete --tenant {} --yes",
            self.database_id
        )
    }
}

impl fmt::Display for ZoneUnfinished {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the tenant-zone removal for {id} is UNFINISHED at the step \"{step}\": {detail}\n\
             The collection database was NOT purged. Finish the zone with: {cmd}\n\
             then run `dumpstar tenant purge {id} --yes` again.",
            id = self.database_id,
            step = self.step,
            detail = self.detail,
            cmd = self.finish_command(),
        )
    }
}

impl std::error::Error for ZoneUnfinished {}

/// Tombstone the tenant's lake key, drop its zone partition and prove both,
/// refusing success until the verdict is proven.
pub fn erase_zone(
    env: &KeyEnv,
    zone: &dyn ObjectPurge,
    config: &TenantZoneConfig,
    registry: &Connection,
    database_id: &str,
    reason: &str,
) -> Result<Deletion, ZoneUnfinished> {
    let unfinished = |step: &'static str, detail: String| ZoneUnfinished {
        database_id: database_id.to_string(),
        step,
        detail,
    };
    let done =
        dumpster_kit_erase::delete(env, zone, config, registry, database_id, Some(reason), None)
            .map_err(|e| {
                unfinished("tombstone the key and drop the partition", format!("{e:#}"))
            })?;
    if !done.verdict.proven() {
        let failed: Vec<String> = done
            .verdict
            .failures()
            .iter()
            .map(|p| format!("{}: {}", p.check, p.detail))
            .collect();
        return Err(unfinished("verify the deletion", failed.join("; ")));
    }
    Ok(done)
}

/// What a purge removed.
#[derive(Debug)]
pub struct Purged {
    pub user: dumpstar_db::registry::User,
    /// Zone objects removed by this run (0 on a repeat).
    pub zone_objects_removed: usize,
}

/// Purge a detached tenant: its zone data and lake key first, then its
/// database. A live tenant is refused before anything is touched.
pub fn purge_tenant(
    env: &KeyEnv,
    zone: &dyn ObjectPurge,
    config: &TenantZoneConfig,
    key_registry: &Connection,
    database_id: &str,
) -> anyhow::Result<Purged> {
    dumpstar_db::tenants::ensure_purgeable(database_id)?;
    let done = erase_zone(
        env,
        zone,
        config,
        key_registry,
        database_id,
        "tenant purged",
    )?;
    let user = dumpstar_db::tenants::purge(database_id)?;
    Ok(Purged {
        user,
        zone_objects_removed: done.dropped.count(),
    })
}

/// [`purge_tenant`] against the zone and key custody the environment names — the
/// `dumpstar tenant purge` path. Failing to reach them is the first unfinished
/// step, not a silent skip.
pub fn purge_tenant_from_env(database_id: &str) -> anyhow::Result<Purged> {
    let env = dumpstar_ship::key_env();
    let open = || -> anyhow::Result<_> {
        let (zone, config) = dumpster_kit_lake::open_tenant_zone_purge(&dumpstar_ship::lake_env())?;
        let registry = dumpstar_ship::registry()?;
        Ok((zone, config, registry))
    };
    // Refuse a live tenant before even looking for credentials.
    dumpstar_db::tenants::ensure_purgeable(database_id)?;
    let (zone, config, registry) = open().map_err(|e| ZoneUnfinished {
        database_id: database_id.to_string(),
        step: "open the tenant zone",
        detail: format!("{e:#}"),
    })?;
    purge_tenant(&env, zone.as_ref(), &config, &registry, database_id)
}
