//! Temporary v8 bridge. Remove after convergence and the old-image rollback window.
use crate::to_anyhow;
use anyhow::{Context, Result, ensure};
use cja::db::MIGRATION_LOCK_ID;
use sha2::{Digest, Sha384};
use sqlx::{
    Connection, PgConnection, PgPool,
    migrate::{Migration, Migrator},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

const FOLDED: [i64; 4] = [
    20_231_210_151_519,
    20_240_228_040_146,
    20_251_109_000_000,
    20_260_206_200_552,
];
const SESSIONS: [i64; 2] = [20_250_413_182_934, 20_261_219_120_000];
const LEGACY: &str = include_str!("../tests/fixtures/pre_adoption/migrations/0008_cja_jobs.sql");
const STAGES: &str = include_str!("../tests/fixtures/canonical_catalog/stages.json");
type Catalog = BTreeSet<String>;
type Deltas = BTreeMap<i64, (Catalog, Catalog)>;
type Ledger = BTreeMap<i64, String>;

pub async fn migrate(pool: &PgPool) -> Result<()> {
    adopt_cja_ledger(pool).await?;
    cja::db::migrate_all(pool, &sqlx::migrate!())
        .await
        .map_err(to_anyhow)
}

pub async fn adopt_cja_ledger(pool: &PgPool) -> Result<()> {
    let mut conn = pool.acquire().await?;
    conn.close_on_drop();
    while !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
        .bind(MIGRATION_LOCK_ID)
        .fetch_one(&mut *conn)
        .await?
    {
        tracing::debug!("migration lock held elsewhere");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let result = adopt(&mut conn).await;
    let unlocked = sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
        .bind(MIGRATION_LOCK_ID)
        .fetch_one(&mut *conn)
        .await;
    let closed = conn.close().await;
    result?;
    ensure!(unlocked?, "migration lock lost");
    closed?;
    Ok(())
}

fn core() -> Result<Migrator> {
    cja::db::combined_migrator(&sqlx::migrate!()).map_err(to_anyhow)
}
fn forwards(core: &Migrator) -> impl Iterator<Item = &Migration> {
    core.iter()
        .filter(|m| !m.migration_type.is_down_migration())
}

async fn ledger(conn: &mut PgConnection, core: &Migrator) -> Result<Ledger> {
    let mut ledger = Ledger::new();
    if !sqlx::query_scalar::<_, bool>("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(&mut *conn)
        .await?
    {
        return Ok(ledger);
    }
    let rows = sqlx::query_as::<_, (i64, bool, Vec<u8>, String)>(
        "SELECT version, success, checksum, row_to_json(m)::text
         FROM _sqlx_migrations m ORDER BY version FOR UPDATE",
    )
    .fetch_all(conn)
    .await?;
    for (v, ok, sum, row) in rows {
        ensure!(ok, "dirty row at version {v}");
        if v == 8 {
            ensure!(sum == Sha384::digest(LEGACY).to_vec(), "drifted v8 copy");
        } else {
            let m = forwards(core)
                .find(|m| m.version == v)
                .with_context(|| format!("unknown ledger version {v}"))?;
            ensure!(sum == m.checksum.as_ref(), "checksum mismatch at {v}");
        }
        ensure!(ledger.insert(v, row).is_none(), "duplicate version {v}");
    }
    Ok(ledger)
}

// Only SQLx commit boundaries and the two intermediate post-baseline states.
fn classify(rows: &Ledger, core: &Migrator) -> Result<BTreeSet<i64>> {
    let all: BTreeSet<_> = forwards(core).map(|m| m.version).collect();
    ensure!(
        all.len() == 24,
        "review adoption stages before adding migrations"
    );
    let mut stage: BTreeSet<_> = rows.keys().copied().collect();
    let mut baseline = all.clone();
    baseline.retain(|v| !SESSIONS.contains(v));
    if stage.remove(&8) {
        let mut legacy = baseline.clone();
        legacy.retain(|v| !FOLDED.contains(v));
        if stage.contains(&FOLDED[0]) {
            legacy.insert(FOLDED[0]);
        }
        ensure!(
            stage == legacy,
            "inconsistent legacy versions: {:?}",
            stage.symmetric_difference(&legacy)
        );
        return Ok(baseline);
    }
    let prefix = stage.iter().eq(all.iter().take(stage.len()));
    ensure!(
        prefix || stage == baseline || {
            baseline.insert(SESSIONS[0]);
            stage == baseline
        },
        "unexpected ledger gap: {stage:?}"
    );
    Ok(stage)
}

async fn adopt(conn: &mut PgConnection) -> Result<()> {
    let core = core()?;
    let mut tx = conn.begin().await?;
    let before = ledger(&mut tx, &core).await?;
    let mut stage = classify(&before, &core)?;
    let legacy = before.contains_key(&8);
    if legacy
        && sqlx::query_scalar::<_, bool>("SELECT to_regclass('sessions') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await?
    {
        stage.extend(SESSIONS);
    }
    preflight(&mut tx, &stage).await?;
    if legacy {
        let deleted =
            sqlx::query("DELETE FROM _sqlx_migrations WHERE version=8 AND success AND checksum=$1")
                .bind(Sha384::digest(LEGACY).to_vec())
                .execute(&mut *tx)
                .await?;
        ensure!(deleted.rows_affected() == 1, "expected one v8 deletion");
        for m in forwards(&core)
            .filter(|m| stage.contains(&m.version) && !before.contains_key(&m.version))
        {
            stamp(&mut tx, m).await?;
        }
        let after = ledger(&mut tx, &core).await?;
        ensure!(
            after.keys().eq(stage.iter()),
            "unexpected baseline versions"
        );
        for (v, row) in before {
            ensure!(
                v == 8 || after.get(&v) == Some(&row),
                "changed preserved version {v}"
            );
        }
    }
    tx.commit()
        .await
        .inspect_err(|e| tracing::error!("adoption commit failed: {e}"))?;
    Ok(())
}

async fn stamp(conn: &mut PgConnection, m: &Migration) -> Result<()> {
    let inserted = sqlx::query(
        "INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time)
        SELECT $1,$2,true,$3,-1 WHERE NOT EXISTS(SELECT FROM _sqlx_migrations WHERE version=$1)",
    )
    .bind(m.version)
    .bind(m.description.as_ref())
    .bind(m.checksum.as_ref())
    .execute(conn)
    .await?;
    ensure!(
        inserted.rows_affected() == 1,
        "expected one insert at {}",
        m.version
    );
    Ok(())
}

async fn preflight(conn: &mut PgConnection, stage: &BTreeSet<i64>) -> Result<()> {
    if sqlx::query_scalar::<_, bool>("SELECT to_regclass('jobs') IS NOT NULL")
        .fetch_one(&mut *conn)
        .await?
    {
        let invalid: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM jobs WHERE (locked_by IS NULL) <> (locked_at IS NULL)",
        )
        .fetch_one(&mut *conn)
        .await?;
        ensure!(invalid == 0, "invalid lock pairs: {invalid}");
    }
    let deltas: Deltas = serde_json::from_str(STAGES)?;
    let mut expected = Catalog::new();
    for v in stage {
        let (removed, added) = deltas.get(v).context("missing catalog stage")?;
        expected.retain(|s| !removed.contains(s));
        expected.extend(added.iter().cloned());
    }
    let actual = catalog(conn, false).await?;
    ensure!(
        actual == expected,
        "catalog conflict: missing {:?}, unexpected {:?}",
        expected.difference(&actual),
        actual.difference(&expected)
    );
    Ok(())
}

// Compare deparsed PG17 definitions, retaining literal whitespace. Gallery
// indexes and columns are compared only in the full rehearsal snapshot.
async fn catalog(conn: &mut PgConnection, full: bool) -> Result<Catalog> {
    let rows=sqlx::query_scalar::<_,String>(r"
    WITH relations AS (
      SELECT oid,relname,relkind,relpersistence FROM pg_class WHERE relnamespace=current_schema()::regnamespace
      AND relname IN ('specimens','rooms','room_specimens','families','family_members','margin_notes','gallery_meta',
      'curators','admin_sessions','oauth_states','oauth_sessions','guest_rooms','thread_rooms','specimen_tags',
      'bot_replies','bot_weekly','specimen_images','tag_suggestions','room_suggestions',
      'jobs','crons','dead_letter_jobs','cron_pauses','sessions')
    ), managed AS (
      SELECT * FROM relations WHERE $1 OR relname IN ('jobs','crons','dead_letter_jobs','cron_pauses','sessions')
    )
    SELECT json_build_array(current_schema(),relname,relkind,relpersistence)::text FROM relations
    UNION ALL SELECT json_build_array('conflicting relation',relname)::text
      FROM pg_class c WHERE relnamespace=current_schema()::regnamespace
      AND relname IN ('idx_crons_name','idx_jobs_fetch_next','sessions_pkey','jobs_pkey',
                      'crons_pkey','dead_letter_jobs_pkey','cron_pauses_pkey')
      AND NOT EXISTS (SELECT FROM pg_index JOIN managed ON indrelid=managed.oid
                      WHERE indexrelid=c.oid)
    UNION ALL SELECT json_build_array(relname,'column',attname,format_type(atttypid,atttypmod),atttypmod,
        attidentity,attgenerated,attnotnull,attcollation::regcollation::text,pg_get_expr(adbin,adrelid))::text
      FROM managed r JOIN pg_attribute a ON attrelid=r.oid LEFT JOIN pg_attrdef ON adrelid=r.oid AND adnum=attnum
      WHERE attnum>0 AND NOT attisdropped
    UNION ALL SELECT json_build_array(relname,'constraint',conname,pg_get_constraintdef(c.oid),convalidated)::text
      FROM managed r JOIN pg_constraint c ON conrelid=r.oid
    UNION ALL SELECT json_build_array(relname,'index',pg_get_indexdef(indexrelid),indisvalid,indisready,indisunique,indisprimary)::text
      FROM managed r JOIN pg_index ON indrelid=r.oid
    UNION ALL SELECT json_build_array(relname,'trigger',pg_get_triggerdef(t.oid),tgenabled)::text
      FROM managed r JOIN pg_trigger t ON tgrelid=r.oid WHERE NOT tgisinternal
    UNION ALL SELECT json_build_array('sessions','function',pg_get_functiondef(oid))::text FROM pg_proc
      WHERE pronamespace=current_schema()::regnamespace AND proname='update_updated_at_column' AND pronargs=0
    ").bind(full).fetch_all(conn).await?;
    Ok(rows.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cja::db::Group;

    async fn old(pool: &PgPool) -> Result<()> {
        Migrator::new(std::path::Path::new(
            "tests/fixtures/pre_adoption/migrations",
        ))
        .await?
        .run(pool)
        .await?;
        Ok(())
    }
    // Only called with isolated databases provisioned by sqlx::test.
    async fn reset(pool: &PgPool) -> Result<()> {
        sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public")
            .execute(pool)
            .await?;
        Ok(())
    }
    async fn snapshot(pool: &PgPool) -> Result<(Vec<String>, Catalog)> {
        let rows = sqlx::query_scalar(
            "SELECT row_to_json(m)::text FROM _sqlx_migrations m ORDER BY version",
        )
        .fetch_all(pool)
        .await?;
        let mut conn = pool.acquire().await?;
        Ok((rows, catalog(&mut conn, true).await?))
    }
    async fn unlocked(pool: &PgPool) -> Result<()> {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE locktype='advisory'
             AND database=(SELECT oid FROM pg_database WHERE datname=current_database())
             AND classid::bigint=$1 AND objid::bigint=$2",
        )
        .bind(MIGRATION_LOCK_ID >> 32)
        .bind(MIGRATION_LOCK_ID & 0xffff_ffff)
        .fetch_one(pool)
        .await?;
        assert_eq!(count, 0);
        Ok(())
    }
    async fn refused(pool: &PgPool) -> Result<String> {
        let before = snapshot(pool).await?;
        let err = migrate(pool).await.unwrap_err();
        assert_eq!(before, snapshot(pool).await?);
        unlocked(pool).await?;
        Ok(format!("{err:#}"))
    }
    async fn complete(pool: &PgPool) -> Result<()> {
        migrate(pool).await?;
        let before = snapshot(pool).await?;
        assert_eq!(before.0.len(), 24);
        let rows: Vec<(i64, String, bool, Vec<u8>)> = sqlx::query_as(
            "SELECT version,description,success,checksum FROM _sqlx_migrations ORDER BY version",
        )
        .fetch_all(pool)
        .await?;
        assert_eq!(
            rows,
            forwards(&core()?)
                .map(|m| (
                    m.version,
                    m.description.to_string(),
                    true,
                    m.checksum.to_vec()
                ))
                .collect::<Vec<_>>()
        );
        cja::db::check_schema_for(pool, &[Group::Jobs, Group::Crons, Group::Sessions]).await?;
        unlocked(pool).await?;
        migrate(pool).await?;
        assert_eq!(before, snapshot(pool).await?);
        unlocked(pool).await
    }

    #[sqlx::test(migrations = false)]
    async fn canonical_catalog_matches_preflight(pool: PgPool) -> Result<()> {
        let core = core()?;
        let all: Vec<_> = forwards(&core).cloned().collect();
        let mut previous = Catalog::new();
        let mut deltas = Deltas::new();
        for n in 0..=all.len() {
            Migrator::with_migrations(all[..n].to_vec())
                .run(&pool)
                .await?;
            let mut conn = pool.acquire().await?;
            let next = catalog(&mut conn, false).await?;
            if n > 0 {
                deltas.insert(all[n - 1].version, (&previous - &next, &next - &previous));
            } else {
                assert!(next.is_empty());
            }
            previous = next;
        }
        let generated = serde_json::to_string_pretty(&deltas)? + "\n";
        if std::env::var("REGENERATE_CATALOG").as_deref() == Ok("1") {
            std::fs::write("tests/fixtures/canonical_catalog/stages.json", generated)?;
            return Ok(());
        }
        assert_eq!(generated, STAGES);
        let reference = snapshot(&pool).await?.1;
        reset(&pool).await?;
        core.run(&pool).await?;
        assert_eq!(reference, snapshot(&pool).await?.1);
        for sessions in 0..=1 {
            reset(&pool).await?;
            Migrator::with_migrations(
                all.iter()
                    .filter(|m| !SESSIONS[sessions..].contains(&m.version))
                    .cloned()
                    .collect(),
            )
            .run(&pool)
            .await?;
            let before = snapshot(&pool).await?;
            adopt_cja_ledger(&pool).await?;
            assert_eq!(before, snapshot(&pool).await?);
            complete(&pool).await?;
            assert_eq!(reference, snapshot(&pool).await?.1);
        }
        Ok(())
    }

    #[sqlx::test(migrations = false)]
    async fn naive_replay_fails_at_cron_index(pool: PgPool) -> Result<()> {
        old(&pool).await?;
        let error = cja::db::migrate_all(&pool, &sqlx::migrate!())
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("idx_crons_name"), "{error:#}");
        assert_eq!(snapshot(&pool).await?.0.len(), 20);
        unlocked(&pool).await?;
        complete(&pool).await
    }

    #[sqlx::test(migrations = false)]
    async fn fresh_and_interrupted_prefixes_resume(pool: PgPool) -> Result<()> {
        adopt_cja_ledger(&pool).await?;
        assert!(
            !sqlx::query_scalar::<_, bool>("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
                .fetch_one(&pool)
                .await?
        );
        complete(&pool).await?;
        let reference = snapshot(&pool).await?.1;
        let core = core()?;
        for n in 0..24 {
            reset(&pool).await?;
            Migrator::with_migrations(forwards(&core).take(n).cloned().collect())
                .run(&pool)
                .await?;
            let before = snapshot(&pool).await?;
            assert_eq!(before.0.len(), n);
            adopt_cja_ledger(&pool).await?;
            assert_eq!(before, snapshot(&pool).await?);
            complete(&pool).await?;
            let after = snapshot(&pool).await?;
            assert_eq!(before.0, after.0[..n]);
            assert_eq!(reference, after.1);
        }
        Ok(())
    }

    #[sqlx::test(migrations = false)]
    async fn concurrent_boots_converge(pool: PgPool) -> Result<()> {
        for legacy in [false, true] {
            if legacy {
                reset(&pool).await?;
                old(&pool).await?;
            }
            let (a, b) = tokio::join!(migrate(&pool), migrate(&pool));
            a?;
            b?;
            unlocked(&pool).await?;
            complete(&pool).await?;
        }
        Ok(())
    }

    #[sqlx::test(migrations = false)]
    async fn upgrade_from_pre_adoption_fixture_converges(pool: PgPool) -> Result<()> {
        let core = core()?;
        Migrator::with_migrations(
            forwards(&core)
                .filter(|m| !SESSIONS.contains(&m.version))
                .cloned()
                .collect(),
        )
        .run(&pool)
        .await?;
        let framework = snapshot(&pool).await?.1;
        core.run(&pool).await?;
        let reference = snapshot(&pool).await?.1;
        reset(&pool).await?;
        old(&pool).await?;
        cja::db::check_schema_for(&pool, &[Group::Jobs, Group::Crons]).await?;
        assert_eq!(framework, snapshot(&pool).await?.1);
        sqlx::raw_sql(
            "INSERT INTO specimens(rkey,cid,collected_on,url) VALUES ('a','b',CURRENT_DATE,'c');
            INSERT INTO gallery_meta VALUES(true,'a','b','c','d','e','f');
            INSERT INTO jobs(job_id,name,payload,priority,locked_by,locked_at,context)
            VALUES(gen_random_uuid(),'test','{}',1,'worker',now(),'ctx');
            INSERT INTO crons VALUES(gen_random_uuid(),'cron',now(),now(),now())",
        )
        .execute(&pool)
        .await?;
        let data = || {
            sqlx::query_scalar::<_, String>(
                "SELECT row_to_json(d)::text FROM
                 (SELECT s,g,j,c FROM specimens s,gallery_meta g,jobs j,crons c) d",
            )
            .fetch_one(&pool)
        };
        let before = data().await?;
        adopt_cja_ledger(&pool).await?;
        let adopted = snapshot(&pool).await?;
        assert_eq!(adopted.0.len(), 22);
        assert_eq!(adopted.1, framework);
        complete(&pool).await?;
        assert_eq!(snapshot(&pool).await?.1, reference);
        assert_eq!(data().await?, before);
        Ok(())
    }

    #[sqlx::test(migrations = false)]
    async fn cli_partial_prefix_converges(pool: PgPool) -> Result<()> {
        old(&pool).await?;
        let core = core()?;
        let first = forwards(&core).find(|m| m.version == FOLDED[0]).unwrap();
        let mut conn = pool.acquire().await?;
        stamp(&mut conn, first).await?;
        let before = ledger(&mut conn, &core).await?;
        drop(conn);
        adopt_cja_ledger(&pool).await?;
        let mut conn = pool.acquire().await?;
        let after = ledger(&mut conn, &core).await?;
        assert_eq!(before[&FOLDED[0]], after[&FOLDED[0]]);
        assert_eq!(
            after
                .keys()
                .filter(|v| !before.contains_key(v))
                .copied()
                .collect::<Vec<_>>(),
            FOLDED[1..]
        );
        drop(conn);
        complete(&pool).await
    }

    #[sqlx::test(migrations = false)]
    async fn sessions_state_matrix(pool: PgPool) -> Result<()> {
        let core = core()?;
        for legacy in [true, false] {
            for mask in 0..4 {
                for shape in 0..4 {
                    reset(&pool).await?;
                    old(&pool).await?;
                    if !legacy {
                        adopt_cja_ledger(&pool).await?;
                    }
                    let mut conn = pool.acquire().await?;
                    for (i, v) in SESSIONS.iter().enumerate() {
                        let m = forwards(&core).find(|m| m.version == *v).unwrap();
                        if i < shape {
                            sqlx::raw_sql(sqlx::AssertSqlSafe(m.sql.as_ref()))
                                .execute(&mut *conn)
                                .await?;
                        }
                        if mask & (1 << i) != 0 {
                            stamp(&mut conn, m).await?;
                        }
                    }
                    if shape == 3 {
                        sqlx::query(
                            "ALTER TABLE sessions DISABLE TRIGGER update_sessions_updated_at",
                        )
                        .execute(&mut *conn)
                        .await?;
                    }
                    drop(conn);
                    let allowed = if legacy {
                        mask == 0 && matches!(shape, 0 | 2)
                    } else {
                        matches!((mask, shape), (0, 0) | (1, 1) | (3, 2))
                    };
                    if allowed {
                        let before = snapshot(&pool).await?;
                        adopt_cja_ledger(&pool).await?;
                        let after = snapshot(&pool).await?;
                        assert_eq!(after.0.len(), 22 + shape);
                        assert_eq!(before.1, after.1);
                        if !legacy {
                            assert_eq!(before.0, after.0);
                        }
                        complete(&pool).await?;
                    } else {
                        refused(&pool).await?;
                    }
                }
            }
        }
        sqlx::query("DROP TABLE sessions").execute(&pool).await?;
        refused(&pool).await?;
        Ok(())
    }

    #[sqlx::test(migrations = false)]
    async fn failure_cases_refuse_and_release_lock(pool: PgPool) -> Result<()> {
        for (change, reason) in [
            (
                "UPDATE _sqlx_migrations SET checksum='x' WHERE version=8",
                "v8",
            ),
            (
                "UPDATE _sqlx_migrations SET checksum='x' WHERE version=20260703120000",
                "20260703120000",
            ),
            (
                "UPDATE _sqlx_migrations SET checksum='x' WHERE version=1",
                "mismatch",
            ),
            (
                "UPDATE _sqlx_migrations SET success=false WHERE version=9",
                "dirty",
            ),
            (
                "ALTER TABLE jobs DROP CONSTRAINT jobs_lock_pair_check; INSERT INTO jobs(job_id,name,payload,priority,context,locked_by) VALUES(gen_random_uuid(),'x','{}',0,'','x')",
                "invalid lock pairs: 1",
            ),
            (
                "ALTER TABLE jobs DROP CONSTRAINT jobs_lock_pair_check; ALTER TABLE jobs ADD CONSTRAINT jobs_lock_pair_check CHECK ((locked_by IS NULL) = (locked_at IS NULL)) NOT VALID",
                "jobs_lock_pair_check",
            ),
            (
                "UPDATE _sqlx_migrations SET version=9999999999 WHERE version=1",
                "unknown ledger",
            ),
            (
                "CREATE FUNCTION update_updated_at_column() RETURNS int LANGUAGE SQL AS 'SELECT 1'",
                "sessions",
            ),
            ("CREATE TABLE sessions_pkey (id int)", "sessions_pkey"),
            ("DROP TABLE jobs", "jobs"),
            ("DELETE FROM _sqlx_migrations WHERE version=1", "legacy"),
            (
                "DELETE FROM _sqlx_migrations WHERE version=20260703120000",
                "legacy",
            ),
            ("DELETE FROM _sqlx_migrations", "catalog"),
            ("ALTER TABLE jobs ALTER run_at DROP DEFAULT", "run_at"),
            ("ALTER TABLE jobs DROP CONSTRAINT jobs_pkey", "jobs_pkey"),
            (
                "DROP INDEX idx_jobs_fetch_next; CREATE INDEX idx_jobs_fetch_next ON jobs(priority,run_at,created_at)",
                "idx_jobs_fetch_next",
            ),
            (
                "DROP INDEX idx_jobs_fetch_next; CREATE INDEX idx_jobs_fetch_next ON jobs(priority DESC,run_at,created_at) WHERE locked_by IS NULL",
                "idx_jobs_fetch_next",
            ),
            (
                "DROP INDEX idx_crons_name; CREATE INDEX idx_crons_name ON crons(name)",
                "idx_crons_name",
            ),
            (
                "CREATE RULE skip_insert AS ON INSERT TO _sqlx_migrations DO INSTEAD NOTHING",
                "expected one insert",
            ),
        ] {
            reset(&pool).await?;
            old(&pool).await?;
            sqlx::raw_sql(change).execute(&pool).await?;
            let error = refused(&pool).await?;
            assert!(error.contains(reason), "{change}: {error}");
        }
        reset(&pool).await?;
        migrate(&pool).await?;
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version=3")
            .execute(&pool)
            .await?;
        assert!(refused(&pool).await?.contains("gap"));
        Ok(())
    }

    #[sqlx::test(migrations = false)]
    async fn rollback_restores_old_binary_and_stamps_existing_sessions(pool: PgPool) -> Result<()> {
        old(&pool).await?;
        let before = snapshot(&pool).await?;
        let v8 = before.0[7].clone();
        complete(&pool).await?;
        let full = snapshot(&pool).await?.1;
        let core = core()?;
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(MIGRATION_LOCK_ID)
            .execute(&mut *tx)
            .await?;
        assert_eq!(ledger(&mut tx, &core).await?.len(), 24);
        let restored = sqlx::query(
            "INSERT INTO _sqlx_migrations
             SELECT * FROM json_populate_record(NULL::_sqlx_migrations,$1::text::json)
             WHERE NOT EXISTS(SELECT FROM _sqlx_migrations WHERE version=8)",
        )
        .bind(v8)
        .execute(&mut *tx)
        .await?;
        assert_eq!(restored.rows_affected(), 1);
        for v in FOLDED.into_iter().chain(SESSIONS) {
            let m = forwards(&core).find(|m| m.version == v).unwrap();
            let deleted = sqlx::query(
                "DELETE FROM _sqlx_migrations WHERE version=$1 AND success AND checksum=$2",
            )
            .bind(v)
            .bind(m.checksum.as_ref())
            .execute(&mut *tx)
            .await?;
            assert_eq!(deleted.rows_affected(), 1);
        }
        tx.commit().await?;
        old(&pool).await?;
        assert_eq!(snapshot(&pool).await?, (before.0, full));
        adopt_cja_ledger(&pool).await?;
        assert_eq!(snapshot(&pool).await?.0.len(), 24);
        complete(&pool).await
    }
}
