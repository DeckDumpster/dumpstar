# Tenants — layout, provisioning, and the production migration

Every tenant gets its own collection database. The card catalog stays a single
shared copy, `ATTACH`ed read-only per connection exactly as it always was.

> **Status: multi-tenant, always, behind Cloudflare Access.** There is no
> single-tenant mode, no opt-in switch and no development bypass. `dumpstar
> serve` refuses to start unless all three Access settings are present; every
> `/api` request must carry a valid token, and the verified email must be bound
> to a tenant in the registry. CI and local development run a real test JWKS
> server (`tests/lib/test-jwks.sh`).

## Layout

```
$DUMPSTAR_HOME/                 # /data in the container, ~/.dumpstar otherwise
  shared.sqlite               # the catalog — ONE copy, shared by every tenant
  registry.sqlite             # handle -> database_id: who owns which file
  tenants/
    <database_id>.sqlite      # one file per user, named by an opaque ULID
    <handle>.sqlite           # ...or by handle, before `dumpstar tenant migrate`
```

A tenant's database is named by its `database_id`, never by the handle of the
person whose collection it holds — that is `pd-fci1`, and it is why a rename
costs one `UPDATE` and a recycled handle cannot inherit a predecessor's replica.
Handle-named files are the pre-migration shape; they still work, and
`dumpstar tenant migrate` moves them over (below).

Two things about that directory are load-bearing:

- **The catalog is not in it.** `shared.sqlite` is rebuildable from upstream
  (`dumpstar setup`) and is deliberately not replicated. Keeping it out of
  `tenants/` means "every `*.sqlite` under `tenants/`" is an exact description
  of the set of things that hold irreplaceable data.
- **The whole set is one glob.** That is the shape Litestream's
  `dir:` + `pattern:` + `watch:` mode wants
  (`deep-dives/litestream-multi-db/RESULT.md` §4), where each replica path is
  *derived from the filename*. Distinct `database_id`s therefore give distinct
  replica prefixes by construction — which forecloses the silent cross-tenant
  substitution that the same spike demonstrated is otherwise possible (§2). And
  because ids are never reissued, that holds across time too: no later database
  can land on a prefix an earlier one used.

## The two identifiers

A user is **two facts joined by a row** in `registry.sqlite`, not one string
doing every job. Which one you are looking at decides what you can do with it.

| | `handle` | `database_id` |
|---|---|---|
| What it is | the user's name — `alice`, `collection` | an opaque ULID — `01K2C7HQ8N3Q4E9YB5R7MDX0VT` |
| Who chooses it | a person, at `dumpstar tenant create` | the registry, and nothing else |
| Where it appears | `$DUMPSTAR_USER`, `dumpstar tenant` arguments | the filename, the S3 replica prefix, `dumpstar tenant purge` |
| On disk | **nowhere** | `tenants/<database_id>.sqlite` |
| Can it change? | yes — `dumpstar tenant rename`, one `UPDATE`, nothing moves | never, for the life of the database |
| In the table | a mutable label; unique among **active** users only | the **PRIMARY KEY** |
| Charset | `[a-z0-9][a-z0-9_-]{0,31}`, a `CHECK` on the column | 26 characters of uppercase Crockford base32, minted here |

Read the "on disk" row twice, because it is the point of the whole design: **a
handle is never a path component.** It is a lookup key and only a lookup key,
so nothing an unauthenticated caller sends is concatenated into a filename, and
a handle someone released cannot inherit its predecessor's file or replica —
the successor gets a new id, so a new file and a new prefix, by construction
(`pd-fci1`, closing `pd-pm7b`).

The handle charset is still narrow, because a handle is a name people type and
a narrow one keeps `alice` and `Alice` from being two users. But it is no longer
load-bearing for safety: a hostile handle is refused for not being in the table,
not for its characters.

Both rules live **in the schema**, not in the accessor — `database_id` is the
primary key, the charset is a `CHECK` on `handle`, and "one live user per
handle" is `CREATE UNIQUE INDEX user_one_active_handle ON user(handle) WHERE
state = 'active'`. So they hold for every writer: the app, a migration, and an
operator with `sqlite3` open on `registry.sqlite`.

## The commands

```bash
dumpstar tenant create <handle>            # register a user; mint an id; write the database
dumpstar tenant list                       # who is registered, and which file is theirs
dumpstar tenant rename <from> <to>         # one column; nothing on disk moves
dumpstar tenant detach <handle> --yes      # release the handle, KEEP the collection
dumpstar tenant purge <database-id> --yes  # destroy a detached collection. Irreversible.
```

`create` mints a `database_id`, writes `tenants/<database_id>.sqlite` with the
user schema applied, and registers the handle against it. The tenant is usable
immediately. It fails if the handle is already taken.

`rename` writes one column. The database keeps its id, therefore its filename,
therefore its Litestream prefix and every LTX file already under it — a user
changing their name costs no replication history. This is the capability the
split buys, and it was impossible while the name *was* the path.

`detach` frees the handle and keeps everything else (see below). `purge` is the
only destructive command here, and it takes an **id**, not a name.

All of them read `$DUMPSTAR_HOME`, so against a running instance prefix with
`podman exec`:

```bash
podman exec systemd-dumpstar-prod dumpstar tenant create alice
podman exec systemd-dumpstar-prod dumpstar tenant list
```

### ⚠️ `tenant remove` no longer deletes anything

**`dumpstar tenant remove <handle> --yes` is now an alias for `detach`.** It used
to unlink the database. It does not any more:

| | before | now |
|---|---|---|
| the handle | freed | freed |
| the collection database | **deleted** | **kept** |
| the S3 replica | left to expire with retention | kept |
| registry row | n/a | kept, still naming them, so the bytes stay attributable |

Every script and every piece of muscle memory that says `tenant remove alice
--yes` still parses and still succeeds — and now means something else. That is
deliberate (it fails safe, and it is gated by
`remove_is_an_alias_for_detach` in `crates/dumpstar-cli/src/tenant.rs`), but it is
exactly the kind of silent change that bites at 3am, so: **if you ran `remove`
expecting the disk space back, you did not get it.** The command tells you so
and prints the second step:

```
Detached alice. The handle is free; the collection was KEPT.
  database 01KZHQVMSVRD4WPNTG9WWRXYC0 at /data/tenants/01KZHQVMSVRD4WPNTG9WWRXYC0.sqlite
  to destroy it: dumpstar tenant purge 01KZHQVMSVRD4WPNTG9WWRXYC0 --yes
```

Hard deletion is that second command, and three things about it are on purpose:

- It takes a **`database_id`**, not a handle. A purge should not be reachable by
  mistyping a live person's name.
- It **refuses an active user** — detach first. So a purge is always the second
  half of a decision already taken, never the whole of one:

  ```
  Error: conflict: user "collection" is still active — `dumpstar tenant detach collection` first
  ```
- It first removes the tenant's tenant-zone data and tombstones its lake key
  (proven the way `dumpstar-erase delete` proves it; if that cannot be proven it
  stops, names the step and leaves the database for a repeat). Then it removes
  the file, its WAL sidecars, and Litestream's local state directory
  for it. The **S3 replica outlives it** until retention expires (6 months;
  `deploy/RESTORE.md`), so a purge is recoverable for that window and permanent
  after it.

Why the inversion: while a name was a filename, the retention window was a
liability — recreate `alice` and the new database sat inside the old one's
replica stream (`pd-pm7b`). With ids, the same window is a safety net, and the
default meaning of "remove" can afford to be the reversible half.

**Reversible in the sense that nothing is destroyed — not in the sense that one
command puts it back.** There is no `tenant attach` yet, and `tenant rename` is
not it: rename addresses a *live* user, and a detached one is not found.
`pd-rtjk` tracks the gap; `deploy/RESTORE.md`, scenario B2, has the hand edit in
the meantime — one column, `state`, because the row never stopped saying who
they were.

## Which file is whose

**A directory listing no longer tells you who exists.** Under opaque ids,
`ls tenants/` answers *how many* collections there are and nothing else. The
registry is the only thing that answers *whose*, so this is an operator step
rather than something you read off the disk:

```bash
podman exec systemd-dumpstar-prod dumpstar tenant list
```
```
HANDLE      DATABASE ID                 CREATED                              STATE     RETIRED                              SCHEMA  STATUS
collection  01KZHQVMMS4CSRASCMG5XRCPC3  2026-08-08T22:28:21.785088095+00:00  active    -                                         1  current
alicia      01KZHQVMQ6GVFQF1R5T7AW1K5X  2026-08-08T22:28:21.862295795+00:00  active    -                                         -  DATABASE MISSING
bob         01KZHQVMSVRD4WPNTG9WWRXYC0  2026-08-08T22:28:21.947244169+00:00  detached  2026-08-09T04:11:07.204416512+00:00        0  behind this build's 1 — adopted on its next open

1 database(s) under /data/tenants that no registered user claims:
  orphan.sqlite
```

It reads the registry, not the directory, and it reports both directions of
disagreement between them — which is what makes it worth running before
anything destructive:

- **`(DATABASE MISSING)`** beside a row — the registry names a database that is
  not on this volume. Restore it by that id (`deploy/RESTORE.md`). Do not try to
  provision your way out: `dumpstar tenant create` refuses a handle that is already
  registered (`conflict: handle "alicia" is already registered`), and detaching
  first so it succeeds would mint a *new* id — a fresh empty collection, with the
  real bytes stranded under the old one.
- **"database(s) … that no registered user claims"** — files no row accounts
  for. Either handle-named databases from before `dumpstar tenant migrate`, or an
  orphan worth understanding before you delete it. `purge` will not touch these:
  it resolves its argument through the registry first
  (`not found: no user with database id …`), so a file nothing claims has to be
  removed by hand, deliberately.

The `detached` rows are the other half of the answer. **A released handle keeps
its row, and the row keeps the person's real name** — `RETIRED` says when they
let it go. The handle is free the instant it is released all the same, because
the uniqueness rule is a *partial* index: `user(handle) WHERE state = 'active'`.
One live bob, any number of retired ones, and no composite string to parse to
tell which is which. Bytes that belong to nobody in particular still belong to
*someone identifiable*, which is the difference between a purge you can justify
and a file you deleted because you could not tell what it was.

So a handle in this table is not a key on its own. `WHERE handle = 'bob'` can
return several rows; the live one is `WHERE handle = 'bob' AND state = 'active'`,
and `database_id` — the primary key — is what addresses a database.

If the registry itself is gone, this question has no answer from the box alone.
That is why it is in the replicated set and why it is restored **first**:
`deploy/RESTORE.md`, scenario C.

## Reading the drift: `dumpstar tenant list`

One database per user means they can legitimately hold different schema
versions: a user created today carries this build's, one restored from a
replica carries whatever it had when it was replicated, and one left over from
before `PRAGMA user_version` landed carries 0. The `SCHEMA` and `STATUS`
columns of the listing above are where that spread is visible — the version
read off each user's own file, and where it stands relative to the running
build.

*behind* is not a problem to fix by hand — the schema is re-applied and the
version stamped on that database's next open. *ahead* is the row that matters:
that database was written by a newer build and this one **refuses to open it**
(the gate in `crates/dumpstar-db/src/schema_version.rs`; the server will not
start for that user). Run the newer build, or restore that database from a
replica taken before the upgrade.

A `-` in `SCHEMA` is the third case, and it is not a version at all: the
registry names a database that is not on this box (`DATABASE MISSING`). A row
with no bytes has no version, and reporting that as `0` would file real drift
under "behind, adopted on its next open".

Reading is not opening. `list` reads each file's header directly, so it neither
stamps nor applies schema — and it still reports a user the server itself
refuses, which is the case an operator is usually running it for.

## How a request finds its tenant

The Cloudflare Access JWT in each `/api` request is validated (RS256 only;
issuer, audience, `exp` and `nbf` checked), the verified email is looked up in
the user registry, and the matching tenant's database is served.

- no token, a malformed token, or any invalid one (expired, not yet valid, wrong
  `aud`, wrong `iss`, unknown `kid`, tampered, `alg=none`, HS256 signed with the
  public key) — **401**;
- a valid token whose email is bound to no active tenant — **403**, naming
  `dumpstar tenant identity add <handle> --email <email>`; nothing is created;
- a valid token for a bound email — that tenant's database.

### The refusal

The refusal is the mechanism. All three of `DUMPSTAR_ACCESS_TEAM_DOMAIN`,
`DUMPSTAR_ACCESS_AUD` and `DUMPSTAR_ACCESS_JWKS_URL` must be set, and the JWKS
must be fetchable at startup:

```
$ dumpstar serve
Error: refusing to start: Cloudflare Access is not configured (DUMPSTAR_ACCESS_TEAM_DOMAIN,
DUMPSTAR_ACCESS_AUD, DUMPSTAR_ACCESS_JWKS_URL not set). ...
```

Detaching a tenant (`dumpstar tenant detach <handle> --yes`) removes access and
keeps the data; `dumpstar tenant reattach <database_id>` restores it, with the
identity bindings it had. `dumpstar tenant purge <database_id> --yes` destroys a
*detached* collection and refuses a live one, and refuses a handle.

### What isolation rests on

A tenant's requests reach a connection opened against that tenant's own
database file, so another tenant's rows are not in scope for any query — there
is no `WHERE tenant_id = ?` that a route could forget. Four things hold that
up, all in `dumpster-kit-tenancy` (`src/tenant.rs`):

- The application state holds **no connection**. The only way to a database is
  `blocking()`, and the only way to name one is a `TenantId` that the
  resolution middleware alone can mint.
- The resolved tenant lives in a task-local for the life of the request.
  Handlers do not pass it, so they cannot pass the wrong one.
- Opening a tenant connection asserts `pragma_database_list` holds exactly
  `main` = that tenant's file and `shared` = the catalog, and fails otherwise.
- A request **cannot reach a database without a `VerifiedIdentity`**: `access::layer`
  runs before `tenant::layer` (outermost `route_layer` first) and
  `VerifiedIdentity`'s constructor is private to `access`. A
  valid Cloudflare JWT is the only source.

**The email is a lookup key, not a filename.** What the identity carries is an
*email address*; what a request is served from is `tenants/<database_id>.sqlite`,
and the two are joined by a row in the user registry (`registry.sqlite`, see
`dumpster-kit-tenancy`, `src/registry.rs`) rather than by string equality. Resolution
is a `SELECT` with the email as a bound parameter, and the only string that
reaches a path constructor is the `database_id` that lookup returned — which
only the registry mints, and which `dumpstar_db::tenant_db_file` re-checks is a
ULID before it becomes a path. An email that is not bound, and one bound to a
detached tenant, both return **403**; neither creates anything. Nothing off the
wire is concatenated into a filename.

Resolution answers in two:

| what the JWT carried | answer |
| --- | --- |
| an email bound to an active tenant | their `database_id`'s database |
| any other email (unbound, detached) | **403**, naming `dumpstar tenant identity add` |

> A database still sitting at `tenants/<handle>.sqlite` names nobody in the
> registry, so its email is a 403 to the resolver until `dumpstar tenant
> migrate` puts it on an id and an identity is bound — see "Migrating onto
> opaque database ids" below. Single-tenant serving is unaffected: it does
> not resolve.

The load-bearing test is
`one_tenant_cannot_reach_another_tenants_collection` in
`crates/dumpstar-server/src/lib.rs`. It asserts the negative — Bob's JWT cannot
read, and cannot delete, Alice's card — and it has been shown to fail when the
resolver is bypassed (see `pd-5emg`).

`tests/tenants/handles.sh` is the container-tier half: the shipped image with
resolution on, asserting the 403 for an unbound email and successful resolution
for a bound one. It also asserts the case production actually runs — with the
flag off, identity-to-tenant mapping is not consulted.

That gate necessarily opens the second opt-in above: it publishes a port, so
the shipped entrypoint binds `0.0.0.0`, which is the combination the refusal
exists for. It is entitled to it — a throwaway container on `127.0.0.1`, two
fixture collections, torn down at the end of the script — and production is
not, which is why nothing under `deploy/` sets either variable. So the gate's
first section runs that same container *without* the opt-in and asserts the
refusal: exits non-zero, never listens, and names the variable. An escape
hatch nobody tests closed is indistinguishable from a guard that was deleted.

### Configuring Access for a deployment

`deploy/dumpstar.container` loads `~/.config/dumpstar/{{INSTANCE}}/access.env`.
`deploy/setup.sh` scaffolds the file on every setup; values default to
commented-out, and the server will not start until the file is filled in.
To configure an instance:

```bash
# setup.sh writes a template if the file does not exist:
bash deploy/setup.sh <instance>

# Then fill in the three values from the Cloudflare Zero Trust dashboard
# (Access > Applications > your app > AUD tag):
editor ~/.config/dumpstar/<instance>/access.env
#   DUMPSTAR_ACCESS_TEAM_DOMAIN=https://<team>.cloudflareaccess.com
#   DUMPSTAR_ACCESS_AUD=<64-char hex>
#   DUMPSTAR_ACCESS_JWKS_URL=https://<team>.cloudflareaccess.com/cdn-cgi/access/certs

# Redeploy to pick up the new env file:
bash deploy/deploy.sh <instance>

# Verify — the container env should show all three Access vars:
podman exec systemd-dumpstar-<instance> env | grep DUMPSTAR_ACCESS
# And an unauthenticated request must fail:
curl -s -o /dev/null -w '%{http_code}' http://localhost:<port>/api/collection
# Expected: 401
```

The file is not in the repo and is not optional: the unit loads it as a
mandatory `EnvironmentFile=`, and the server refuses to start with it empty.
Test instances (`deploy/setup.sh --test`) therefore need a test JWKS server and
its three values — never a bypass.

**The AUD tag is an environment fact, not a secret**, but it is
instance-specific and only readable from the Cloudflare dashboard. The team
domain and JWKS URL follow the same pattern across all applications on a
team; only the AUD tag is per-application.

## Migrating the existing production database

The production data directory predates `tenants/`: its collection sits at
`/data/collection.sqlite`, beside the catalog. Migration makes it tenant
`collection` — the first tenant — by moving that one file.

`dumpstar tenant adopt` does it. It is a `rename(2)` within the data directory:
no bytes are copied, and it cannot half-finish. Before renaming it checkpoints
the WAL with `PRAGMA wal_checkpoint(TRUNCATE)` so the moved file is complete on
its own, and **refuses to proceed if the checkpoint reports the database busy**
— moving a file out from under a running server leaves it writing to an
unlinked inode.

That check catches an app that is actively serving, but it cannot see an idle
open handle. **Stop the services first anyway.**

Litestream's own per-database state directory (`.collection.sqlite-litestream`,
holding the LTX cache and txid) moves with the database. It has to: left
behind, the sidecar would treat the relocated file as a brand-new database
while its S3 prefix already holds months of history.

### Backups across the migration — read this first

The sidecar no longer replicates one named database. `deploy/litestream.yml`
watches `tenants/` and **derives** each tenant's replica prefix from its
filename, which is what makes adding a tenant free and a cross-tenant prefix
collision impossible (`pd-fof4`). The cost is that tenant `collection` gets a new
prefix:

```
before   s3://<bucket>/prod/collection
after    s3://<bucket>/prod/tenants/collection.sqlite
```

**The retention policy does not change** — still `interval: 24h`,
`retention: 4320h`, still a 180-day window. But the *new* prefix's history starts
at cutover, so for the first 180 days after the migration, recovery splits in
two:

- **After the cutover** → `bash deploy/restore-litestream.sh prod collection`,
  which reads the derived prefix.
- **Before the cutover** → the old prefix, addressed directly by URL. Nothing
  writes to it any more and nothing prunes it, so it stays exactly as deep as it
  was on the day you cut over:

  ```bash
  set -a; . ~/.config/dumpstar/prod/litestream.env; set +a
  # DUMPSTAR_LITESTREAM_IMAGE — the pinned version, from the one place it lives.
  # Never `:latest`: a retag once deleted the log line backup-check reads (pd-pfxf).
  . deploy/litestream-lib.sh
  D=$(mktemp -d); chmod 777 "$D"
  podman run --rm --user 0 -v "$D:/out" \
      -v ~/.config/dumpstar/prod/aws/config:/aws/config:ro \
      --secret dumpstar-prod-backup-s3,type=mount,target=/aws/credentials \
      -e AWS_CONFIG_FILE=/aws/config -e AWS_SHARED_CREDENTIALS_FILE=/aws/credentials \
      -e AWS_PROFILE=dumpstar "$DUMPSTAR_LITESTREAM_IMAGE" \
      restore -integrity-check full -timestamp 2026-07-01T00:00:00Z -o /out/old.sqlite \
      "s3://${LITESTREAM_S3_BUCKET}/prod/collection?region=${LITESTREAM_S3_REGION}"
  sqlite3 "$D/old.sqlite" 'SELECT count(*) FROM collection;'
  ```

  Verified against the live production replica on 2026-08-07: point-in-time
  restores at 60, 37 and 6 days back returned 4600 / 4622 / 4763 rows.

**Do not try to migrate the history by copying the prefix.** `aws s3 cp` moves
all 618 objects and a *latest* restore from the copy succeeds with a passing
integrity check — but every `-timestamp` restore against it fails with
`timestamp does not exist`, because Litestream resolves point-in-time from the
S3 object's `LastModified` and a copy resets it to the copy time. A copied
prefix looks like a working backup and has silently lost its recovery window,
which is worse than leaving the original where it is. Tested 2026-08-07.

Once the new prefix is 180 days deep, the old one is redundant and can be
deleted.

```bash
INSTANCE=prod

# 1. Stop every writer: the app AND the Litestream sidecar.
systemctl --user stop dumpstar-${INSTANCE} dumpstar-litestream-${INSTANCE}

# 2. Move the collection into the tenant layout.
podman run --rm -v dumpstar-${INSTANCE}-data:/data -e DUMPSTAR_HOME=/data \
    --entrypoint dumpstar localhost/dumpstar:${INSTANCE} tenant adopt collection

# 3. Point the backup sidecar at the tenants DIRECTORY (see "Backups" below —
#    this step changes the replica prefix, and that has consequences).
sed -i -e 's|^LITESTREAM_DB_PATH=.*|LITESTREAM_TENANTS_DIR=/data/tenants|' \
       -e "s|^LITESTREAM_S3_PATH=.*|LITESTREAM_S3_PATH=${INSTANCE}/tenants|" \
    ~/.config/dumpstar/${INSTANCE}/litestream.env
grep -q '^LITESTREAM_S3_ENDPOINT=' ~/.config/dumpstar/${INSTANCE}/litestream.env \
    || echo 'LITESTREAM_S3_ENDPOINT=' >> ~/.config/dumpstar/${INSTANCE}/litestream.env

# 4. Start both back up.
systemctl --user start dumpstar-${INSTANCE} dumpstar-litestream-${INSTANCE}
```

### Verify

```bash
INSTANCE=prod
# The collection is where it should be, and has its rows.
podman exec systemd-dumpstar-${INSTANCE} dumpstar tenant list        # -> collection, schema current
MP=$(podman volume inspect -f '{{.Mountpoint}}' dumpstar-${INSTANCE}-data)
sqlite3 "file:${MP}/tenants/collection.sqlite?mode=ro" 'SELECT count(*) FROM collection;'
# Nothing left at the old location.
ls "${MP}/collection.sqlite" 2>&1     # -> No such file or directory
# The catalog did NOT move.
ls -l "${MP}/shared.sqlite"
# Backups are still flowing. This step is only evidence because backup-check.sh
# now FAILS when it cannot verify (pd-1717): on 2026-08-08 this exact command
# printed "skipping", exited 0, and was read as a pass while Litestream sat
# ACTIVE with txid.replica pinned at zero. Non-zero exit here means the
# migration did not finish, whatever `systemctl is-active` says.
bash deploy/backup-check.sh ${INSTANCE}
# And the whole alarming picture, if this instance is meant to be armed.
bash deploy/alarm-status.sh ${INSTANCE}
```

### Rollback

`dumpstar tenant revert` is `adopt` run backwards — the same checkpoint, the same
`rename(2)`, the opposite direction — so a build that predates the tenant
layout finds its collection exactly where it left it.

```bash
INSTANCE=prod
systemctl --user stop dumpstar-${INSTANCE} dumpstar-litestream-${INSTANCE}

podman run --rm -v dumpstar-${INSTANCE}-data:/data -e DUMPSTAR_HOME=/data \
    --entrypoint dumpstar localhost/dumpstar:${INSTANCE} tenant revert collection

# Restore the pre-tenants backup target too (single DB, original prefix).
sed -i -e 's|^LITESTREAM_TENANTS_DIR=.*|LITESTREAM_DB_PATH=/data/collection.sqlite|' \
       -e "s|^LITESTREAM_S3_PATH=.*|LITESTREAM_S3_PATH=${INSTANCE}/collection|" \
    ~/.config/dumpstar/${INSTANCE}/litestream.env

# Roll the code back too — the tenant-layout build refuses to run against an
# un-adopted data dir (see below).
git -C ~/dumpstar checkout <pre-tenant-commit> && bash deploy/deploy.sh ${INSTANCE}

systemctl --user start dumpstar-${INSTANCE} dumpstar-litestream-${INSTANCE}
```

Rollback is only ever needed while the code and the data disagree. Once the
tenant-layout build is running against an adopted data dir, the relevant
recovery mechanism is the S3 replica (`deploy/RESTORE.md`), not this.

### If you forget step 2

The app will not quietly come up with an empty collection. `user_db_path`
refuses to hand out `tenants/<handle>.sqlite` while an un-adopted database still
sits at the old location, and says so:

```
collection database for tenant "collection" is still at the pre-tenants
location /data/collection.sqlite and has not been adopted into /data/tenants.
Run `dumpstar tenant adopt collection` (see deploy/TENANTS.md).
```

A collection silently reading as empty is the worst outcome available to this
change, so it is the one the code makes impossible.

## Migrating onto opaque database ids

The migration above puts the collection at `tenants/collection.sqlite` — named
by the *handle* of the user whose collection it is. This one puts it on an
opaque `database_id`, so the handle stops being a filename at all:

```
before   tenants/collection.sqlite
after    tenants/01K2C7HQ8N3Q4E9YB5R7MDX0VT.sqlite   + a row in registry.sqlite
```

`dumpstar tenant migrate` does it: for every handle-named database under
`tenants/`, it registers the handle, mints a `database_id`, and renames the file
to match. Same mechanics as `adopt` — a `rename(2)` after a
`wal_checkpoint(TRUNCATE)` that **refuses if the database is busy** — one
transaction per database, so an interruption leaves the ones already done done.

It is **idempotent**: a second run finds no handle-named files and does nothing.

### This is not a startup gate, deliberately

`dumpstar serve` serves an un-migrated data directory exactly as it finds it, and
prints which database it opened and that it is not on the model yet:

```
dumpstar: tenant "collection" -> /data/tenants/collection.sqlite (named by handle, NOT YET MIGRATED)
warning: tenant "collection" is served from /data/tenants/collection.sqlite, which is named by handle …
```

A required migration is what took production down on the first automated deploy
of the previous epic (`pd-uoph`), and production is single-tenant. So this one
does not gate startup: the box keeps running and migrates when you choose.

What the app still refuses is coming up **empty**. A registry row naming a
database that is not on disk is a startup failure with the id in the message,
not a fresh empty collection — and neither is a handle that nothing on this
volume knows about.

### Backups across this migration — read this first

The file is **renamed**, and `deploy/litestream.yml` derives each replica prefix
from the filename. So the rename does not move a replica; it starts a new, empty
one:

```
before   s3://<bucket>/prod/tenants/collection.sqlite
after    s3://<bucket>/prod/tenants/01K2C7HQ8N3Q4E9YB5R7MDX0VT.sqlite
```

Same split as the `adopt` cutover: recovery **after** the cutover reads the new
prefix (`deploy/restore-litestream.sh prod <database-id>` — it takes the id, and
`dumpstar tenant list` is what tells you whose it is); recovery **before** it
addresses the old prefix by URL, which stops advancing and keeps everything it
had. Do not try to copy the history across — `aws s3 cp` resets `LastModified`
and every `-timestamp` restore against the copy fails.

**Litestream's per-database state directory is removed by the rename, not moved
with it.** That is the opposite of what `adopt` does, and the difference is
whether the *filename* changes: `adopt` keeps the name, this changes it. Carrying
the state across a prefix change is exactly what left production replicating
nothing while the unit reported healthy — `txid.replica` stuck at
`0000000000000000` while `txid.db` climbed (`pd-1717`).

```bash
INSTANCE=prod

# 1. Stop every writer: the app AND the Litestream sidecar.
systemctl --user stop dumpstar-${INSTANCE} dumpstar-litestream-${INSTANCE}

# 2. Look before you leap.
podman run --rm -v dumpstar-${INSTANCE}-data:/data -e DUMPSTAR_HOME=/data \
    --entrypoint dumpstar localhost/dumpstar:${INSTANCE} tenant migrate --dry-run

# 3. Migrate. It prints the handle -> database_id mapping it created; that
#    mapping is the only thing that says which ULID-named file is whose.
podman run --rm -v dumpstar-${INSTANCE}-data:/data -e DUMPSTAR_HOME=/data \
    --entrypoint dumpstar localhost/dumpstar:${INSTANCE} tenant migrate

# 4. Start both back up. No config edit: the sidecar watches the DIRECTORY and
#    derives the new prefix from the new filename by itself.
systemctl --user start dumpstar-${INSTANCE} dumpstar-litestream-${INSTANCE}
```

### Verify

```bash
INSTANCE=prod
# Who is registered, and where. The handle is no longer readable off the disk,
# so this is the only thing that answers it.
podman exec systemd-dumpstar-${INSTANCE} dumpstar tenant list
DB_ID=$(podman exec systemd-dumpstar-${INSTANCE} dumpstar tenant list \
        | awk '$1=="collection" && $4=="active"{print $2}')

# The collection is in the file that id names, and has its rows.
MP=$(podman volume inspect -f '{{.Mountpoint}}' dumpstar-${INSTANCE}-data)
sqlite3 "file:${MP}/tenants/${DB_ID}.sqlite?mode=ro" 'SELECT count(*) FROM collection;'
# Nothing left under the old name, and no Litestream state under either name.
ls "${MP}/tenants/collection.sqlite" 2>&1                    # -> No such file
ls -d "${MP}/tenants/.collection.sqlite-litestream" 2>&1     # -> No such file
# The app came up on the registered database, with no un-migrated warning.
journalctl --user -u dumpstar-${INSTANCE} -n 20 | grep 'dumpstar: tenant'

# BACKUPS — the step that matters, and the one the last migration skipped.
# `is-active` and "snapshot complete" both said healthy while nothing replicated.
# The replica must move off zero and converge on the local LTX position;
# backup-check measures exactly that (the sidecar logs at INFO, no sync lines).
bash deploy/backup-check.sh ${INSTANCE}
```

### Rollback

`dumpstar tenant unmigrate` is the inverse: every registered user's database goes
back to `tenants/<handle>.sqlite` and their registry row is dropped, so a build
predating the registry finds what it expects. Detached users are left as they
are and reported — a released handle is not a filename to give a database back.

```bash
INSTANCE=prod
systemctl --user stop dumpstar-${INSTANCE} dumpstar-litestream-${INSTANCE}
podman run --rm -v dumpstar-${INSTANCE}-data:/data -e DUMPSTAR_HOME=/data \
    --entrypoint dumpstar localhost/dumpstar:${INSTANCE} tenant unmigrate
systemctl --user start dumpstar-${INSTANCE} dumpstar-litestream-${INSTANCE}
```

The rollback renames too, so it changes the replica prefix back and the same
backup warning applies in reverse — check `txid.replica` afterwards.

`tests/tenants/upgrade.sh` runs this whole sequence in CI against the shipped
image: an old-layout volume, migrated, rolled back, and migrated again, with the
served collection asserted byte-identical at every step.

## Recovering one tenant

`deploy/RESTORE.md`, "Restoring ONE tenant while the others stay live".
`deploy/restore-litestream.sh <instance> <tenant>` restores exactly one tenant
from its own derived prefix; `tests/litestream/drill.sh` runs that procedure in
CI — in place, in time, and onto a bare volume — and asserts the other tenants
come out byte-identical.

## Recreating a handle someone else used to have

A released handle can be registered again immediately, and the new user gets a
new `database_id` — so a new file, and a new S3 replica prefix. The predecessor's
collection stays where it was, under the id that names it, until it is purged and
its retention expires. Nothing about the new user addresses it.

That is the whole reason a handle stopped being a filename, so it is gated rather
than asserted: `tests/litestream/recreate.sh` creates a user, writes a
recognisable card, removes her, purges her local database, creates the handle
again, and shows that no restore of the second user — latest, or point-in-time at
the exact instant the first user's card was live — produces that card, while the
card is demonstrably still in the bucket and still healthy under the old id. The
same script replicates a handle-named database beside it and shows the old
addressing handing the deleted user's card straight back, so the absence in the
first half means something. It runs in `deploy/ci.sh`.

## Authentication — Pocket ID sign-in (sp-yxan2n)

`dumpstar serve` signs users in itself against Pocket ID (`https://id.gantt.pub`) with
`dumpster-kit-oidc`: authorization code + PKCE, scopes `openid email profile groups`. It reads
`DUMPSTAR_OIDC_*` from `~/.config/dumpstar/<instance>/oidc.env` (scaffolded commented out, mode
600; the operator places the client id, secret and cookie key there, never in git):

```
DUMPSTAR_OIDC_ISSUER           https://id.gantt.pub
DUMPSTAR_OIDC_CLIENT_ID / _CLIENT_SECRET   the Pocket ID OIDC client
DUMPSTAR_OIDC_REDIRECT_URL     https://star.dumpster.cards/auth/callback
DUMPSTAR_OIDC_REQUIRED_GROUP   dumpstar-users
DUMPSTAR_OIDC_COOKIE_KEY       >= 32 bytes, hex or base64 (openssl rand -hex 32)
```

Sessions last 30 days, renewed on use (any request made more than a day after the cookie was
issued gets a fresh one); `DUMPSTAR_OIDC_SESSION_TTL_SECS` is left unset. A sign-in started from
`http://` is sent on to the redirect URL's https origin and completes there (sp-fjrnga).

A change (any method but GET, HEAD and OPTIONS) let in by the session cookie must come from the
redirect URL's origin (scheme, host, port): its `Origin`, or `Sec-Fetch-Site: same-origin` when it
sends none; anything else is a 403. A request with a verified access token needs neither.

Setting **any** `DUMPSTAR_OIDC_*` variable selects this mode and then all of them are required.
In it every path needs a session except `/health`, `/api/backup-status` and `/auth/*`; a page
without one is sent to Pocket ID, an `/api` call is a 401, and a signed-in user outside
`dumpstar-users` is a 403. The tenant is the one the session's email is bound to
(`dumpstar tenant identity add`), exactly as the Access email was; an unbound email is a 403.
The header's "Sign out" link is `/auth/logout`: it ends the app session and Pocket ID's.

**Agent tools (`/mcp`).** Set `DUMPSTAR_MCP_RESOURCE=https://star.dumpster.cards/mcp` (in the same
`oidc.env`; it needs the `DUMPSTAR_OIDC_*` block) to serve the MCP endpoint. Pocket ID is the
authorization server: the server only validates the bearer access token (signature from Pocket ID's
JWKS, `iss`, `aud` equal to that URL, `exp`), requires the same group and resolves the tenant from the
token's email through the registry, exactly as a browser session does. The URL must be registered in
Pocket ID as an API resource. `/mcp` and `/.well-known/oauth-protected-resource*` skip the browser
sign-in; a bearer token is honoured nowhere else, and the cookie session is not accepted on `/mcp`.
Unset, `/mcp` does not exist. `/api` also accepts the same bearer tokens (`Authorization: Bearer`) beside
the browser cookie, resolved to the same tenant: a token minted for the MCP resource works there, so a
client that signed in for `/mcp` (Claude Code) can call the REST surface. `DUMPSTAR_API_RESOURCE`
(e.g. `https://star.dumpster.cards/api`, also an API resource in Pocket ID) names an additional audience
`/api` accepts; unset, the MCP audience alone. A bad token is a 401, never a redirect. Metrics go to `DUMPSTER_OTLP_METRICS_ENDPOINT`; the prod deploy sets it to the product stack's VictoriaMetrics (`http://100.95.160.116:8428/opentelemetry/v1/metrics`, the tailnet address VictoriaMetrics listens on), and other instances leave it unset.

With no `DUMPSTAR_OIDC_*` set the server runs behind Cloudflare Access as before (the
`access.env` section below); with OIDC configured, the Cloudflare JWT is not consulted.

**Automation paths.** Nothing reaches dumpstar with a Cloudflare service token. The only
machine-read endpoint is `/api/backup-status` (backup freshness timestamps, no tenant data), which
`alarm-status.sh` reads from localhost and which was already public in the app, so it needs
neither a narrow Access app nor a bearer token; it and `/health` are the OIDC bypass list
(`OIDC_BYPASS_PATHS` in `dumpstar-server`).

## Authentication — Cloudflare Access JWT validation

Cloudflare Access JWT validation is in place
(`dumpster-kit-tenancy`, `src/access.rs`). When configured, every request to
`/api/*` must carry a valid RS256 JWT from Cloudflare Access, either in the
`Cf-Access-Jwt-Assertion` header or the `CF_Authorization` cookie. A request
with a missing or invalid token returns **401**.

The layer is **opt-in by configuration**: set all three env vars below and
the server enforces authentication. Leave them unset (the default) and the
server starts without the authentication layer — suitable for CI instances and
local development. There is no separate disable flag; configuration IS the
opt-in.

When configured, a JWKS fetch failure at startup is a failed startup. The vars
must all be present or all absent; a partial set (some but not all) is a
misconfiguration and the server refuses to start.

```
DUMPSTAR_ACCESS_TEAM_DOMAIN   full team URL, e.g. https://myteam.cloudflareaccess.com
DUMPSTAR_ACCESS_AUD           the Access application's audience tag
DUMPSTAR_ACCESS_JWKS_URL      the JWKS endpoint — explicit so tests can point at localhost
```

Prod: set all three in `~/.config/dumpstar/access.env` and add
`EnvironmentFile=%h/.config/dumpstar/access.env` to the Quadlet unit.

## Onboarding someone

Five steps. Steps 1, 2, 4 and 5 can be done from the box; step 3 requires
the Cloudflare Access dashboard and is a Ryan-only handoff.

**Step 1 — create the tenant**

```bash
dumpstar tenant create <handle>
dumpstar tenant list          # verify the new row appears as 'active'
```

This allocates a new opaque `database_id`, creates `tenants/<id>.sqlite`, and
registers the handle. No data is in the collection yet; the user will populate
it themselves.

**Step 2 — bind their email**

```bash
dumpstar tenant identity add <handle> --email <their-cloudflare-login-email>
```

This is what connects a Cloudflare Access identity to a tenant. The email
must match exactly what Cloudflare uses in the JWT `email` claim — typically
the address on their Cloudflare account. If they have multiple addresses, bind
each one separately; any bound email opens their collection.

```bash
dumpstar tenant identity list <handle>   # confirm the binding is there
```

**Step 3 — add to Cloudflare Access [Ryan hands this off]**

In the Cloudflare Zero Trust dashboard, add the new user's email to the Access
policy protecting the app (or to the relevant include rule). Until this is done
the user cannot obtain a valid JWT and will get a 403 from the gateway before
the request even reaches the server. This step cannot be scripted from the box.

**Step 4 — confirm Litestream replication**

Wait one full Litestream cycle (~5-10s) then check that the new database_id
appears in S3:

```bash
database_id=$(sqlite3 "$DUMPSTAR_HOME/registry.sqlite" \
    "SELECT database_id FROM user WHERE handle='<handle>'")
dumpstar tenant list     # also shows the database path
# Then confirm the S3 replica exists:
aws --profile dumpstar-litestream s3 ls \
    "s3://<bucket>/${database_id}/"
```

The Litestream sidecar replicates every tenant database under its own id
prefix, so isolation is structural: only the owner's `database_id` is the
prefix, and a restore with the wrong prefix finds nothing.

**Step 5 — confirm access**

Ask the user to visit the app and confirm they can reach `/collection`. Their
browser will obtain a Cloudflare Access JWT automatically via the Access login
flow. If they see a 403, check that step 2 used the correct email and that
step 3 was completed.

---

**Edge cases**

*They log in before step 2 is done* — the JWT is valid (Cloudflare accepted
them) but the email is unbound in the registry. The server answers 403 and
names the fix (`dumpstar tenant identity add`). Run step 2 and the next request
succeeds with no restart.

*Their email address changes* — remove the old binding and add the new one:

```bash
dumpstar tenant identity remove <handle> --email <old-email>
dumpstar tenant identity add    <handle> --email <new-email>
```

No server restart needed. The registry lookup is per-request.

*They want out* — detach the handle so it can be reused, then remove them from
Cloudflare Access (Ryan), then purge the database if they want hard deletion:

```bash
dumpstar tenant detach <handle> --yes
# Ryan: remove from Cloudflare Access policy
dumpstar tenant purge <database-id> --yes   # irreversible; removes the tenant's zone data and tombstones its lake key
```

`detach` releases the handle for reuse but keeps the database and its S3
replica; `purge` first removes the tenant's zone data and tombstones its lake key (proven, or it stops and names
the step), then drops the local database; the zone's prior object versions expire under the noncurrent-version rule. See `deploy/DELETION.md` for the full tenant-zone erasure.

---

**Isolation proof (run on the real deployment)**

After onboarding a second user, these four properties must hold before the
setup can be called complete. Run them from the box against the live instance:

1. **Alice's JWT opens Alice's collection** — `curl` with Alice's JWT from the
   `/api/collection` route returns 200 and the response body contains Alice's
   cards only.

2. **Alice's JWT cannot open Bob's collection** — there is no route parameter
   that lets Alice address Bob's endpoint; every `/api` route resolves the
   tenant from the verified email in the JWT, and Alice's email maps to Alice's
   `database_id`. If Bob's collection were somehow served to Alice, the cards
   themselves would look wrong (different inventory).

3. **An expired or tampered JWT is rejected** — modify the last character of
   Alice's JWT and `curl` the same route; the server answers 401.

4. **No ambient identity** — `curl` the same route with no JWT header and no
   `CF_Authorization` cookie; the server answers 401.

Properties 3 and 4 are also what `tests/tenants/handles.sh` §7-§8 assert
against the shipped image on every CI run. The container-tier gate is the
repeatable record; the above is the human-readable procedure for the first
time a real second account is live.

## What is not here yet

- **Per-user UI chrome** — the frontend does not yet show which account is
  active (name, avatar, logout link). The Access JWT is validated on every
  `/api` request and the correct collection is served; the display layer above
  that is deferred.
