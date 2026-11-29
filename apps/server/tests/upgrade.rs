//! v0.9.0 upgrade safety: a catalog from an older schema is copied before
//! it is migrated, and a catalog from a newer DiskX is refused.

mod common;

use std::path::{Path, PathBuf};

use common::Lab;
use diskx_server::db::{known_migrations, ClientStore, StoreError};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::SqlitePool;

fn migrations_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../migrations")
}

/// A catalog exactly as an older DiskX left it: only the first `keep`
/// migrations, applied by sqlx itself.
async fn older_catalog(lab: &Lab, keep: usize) -> SqlitePool {
    let subset = lab.path("old-migrations");
    std::fs::create_dir_all(&subset).unwrap();
    let mut files: Vec<_> = std::fs::read_dir(migrations_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "sql"))
        .collect();
    files.sort();
    for f in files.iter().take(keep) {
        std::fs::copy(f, subset.join(f.file_name().unwrap())).unwrap();
    }
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(lab.catalog())
            .create_if_missing(true)
            .foreign_keys(true),
    )
    .await
    .unwrap();
    sqlx::migrate::Migrator::new(subset.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    pool
}

#[tokio::test]
async fn an_older_catalog_is_copied_then_upgraded() {
    let lab = Lab::new();
    let known = known_migrations();
    assert!(known.len() >= 2);
    let pool = older_catalog(&lab, 1).await;
    sqlx::query(
        "INSERT INTO clients (id, mac, state) VALUES ('00000000-0000-4000-8000-000000000901', '52:54:00:00:09:01', 'discovered')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let store = ClientStore::open(&lab.catalog()).await.unwrap();
    assert_eq!(
        store.count().await.unwrap(),
        1,
        "the client survived the upgrade"
    );
    let applied: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(store.pool())
            .await
            .unwrap();
    assert_eq!(applied, known, "every migration is now applied");
    store.close().await;

    // The copy is the catalog as it was before: schema 1, with the client.
    let copy = lab.path(&format!("catalog.db.pre-migration-{}", known[0]));
    assert!(copy.exists(), "no pre-migration copy at {}", copy.display());
    let old = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&copy).read_only(true))
        .await
        .unwrap();
    let old_applied: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
        .fetch_all(&old)
        .await
        .unwrap();
    assert_eq!(old_applied, vec![known[0]]);
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clients")
        .fetch_one(&old)
        .await
        .unwrap();
    assert_eq!(n, 1);
    old.close().await;

    // Rolling back means putting the copy in place; the older binary would
    // then find exactly the schema it knows.
    // A stale write-ahead log must go with it.
    for leftover in ["catalog.db", "catalog.db-wal", "catalog.db-shm"] {
        let _ = std::fs::remove_file(lab.path(leftover));
    }
    std::fs::copy(&copy, lab.catalog()).unwrap();
    let rolled = older_catalog(&lab, 1).await;
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clients")
        .fetch_one(&rolled)
        .await
        .unwrap();
    assert_eq!(n, 1);
    rolled.close().await;
}

fn copy_names(lab: &Lab) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(lab.dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("pre-migration"))
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_repeated_attempt_on_the_same_catalog_keeps_one_copy() {
    // What a restart loop over a failing migration would do: the copy it
    // takes each time is the one already there.
    let lab = Lab::new();
    let pool = older_catalog(&lab, 2).await;
    let schema = known_migrations()[1];
    let copy = lab.path(&format!("catalog.db.pre-migration-{schema}"));
    sqlx::query("VACUUM INTO ?1")
        .bind(copy.to_string_lossy().into_owned())
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    ClientStore::open(&lab.catalog())
        .await
        .unwrap()
        .close()
        .await;
    assert_eq!(
        copy_names(&lab),
        vec![format!("catalog.db.pre-migration-{schema}")]
    );
}

#[tokio::test]
async fn upgrading_again_after_a_rollback_takes_a_fresh_copy() {
    use diskx_server::upgrade::{copies, rollback};
    let lab = Lab::new();
    let schema = known_migrations()[0];
    older_catalog(&lab, 1).await.close().await;
    ClientStore::open(&lab.catalog())
        .await
        .unwrap()
        .close()
        .await;
    rollback(&lab.catalog(), None).await.unwrap();
    // The older DiskX runs again and records a client.
    let pool = older_catalog(&lab, 1).await;
    sqlx::query(
        "INSERT INTO clients (id, mac, state) VALUES ('00000000-0000-4000-8000-000000000902', '52:54:00:00:09:02', 'discovered')",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let store = ClientStore::open(&lab.catalog()).await.unwrap();
    assert_eq!(store.count().await.unwrap(), 1);
    store.close().await;

    let found = copies(&lab.catalog()).unwrap();
    assert_eq!(found.len(), 2, "{found:?}");
    let newest = found.last().unwrap();
    assert_eq!((newest.schema, newest.generation), (schema, 0));
    let old = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&newest.path))
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clients")
        .fetch_one(&old)
        .await
        .unwrap();
    assert_eq!(
        n, 1,
        "the newest copy holds the client recorded after the rollback"
    );
    old.close().await;
    assert_eq!(found[0].generation, 1);
}

#[tokio::test]
async fn a_catalog_from_a_newer_diskx_is_refused() {
    let lab = Lab::new();
    let store = ClientStore::open(&lab.catalog()).await.unwrap();
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, installed_on, success, checksum, execution_time) \
         VALUES (99990101000000, 'from the future', CURRENT_TIMESTAMP, 1, x'00', 0)",
    )
    .execute(store.pool())
    .await
    .unwrap();
    store.close().await;
    match ClientStore::open(&lab.catalog()).await {
        Err(StoreError::NewerCatalog { applied, known, .. }) => {
            assert_eq!(applied, 99990101000000);
            assert_eq!(known, *known_migrations().last().unwrap());
        }
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("a newer catalog was opened"),
    }
}

#[tokio::test]
async fn an_up_to_date_catalog_gets_no_copy() {
    let lab = Lab::new();
    ClientStore::open(&lab.catalog())
        .await
        .unwrap()
        .close()
        .await;
    ClientStore::open(&lab.catalog())
        .await
        .unwrap()
        .close()
        .await;
    let copies = std::fs::read_dir(lab.dir.path())
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("pre-migration")
        })
        .count();
    assert_eq!(copies, 0);
}

#[tokio::test]
async fn status_reports_the_schema_without_migrating() {
    use diskx_server::upgrade::{status, SchemaState};
    let lab = Lab::new();
    assert_eq!(
        status(&lab.catalog()).await.unwrap().state,
        SchemaState::Absent
    );
    older_catalog(&lab, 1).await.close().await;
    let s = status(&lab.catalog()).await.unwrap();
    assert_eq!(s.state, SchemaState::NeedsUpgrade);
    assert_eq!(s.applied, vec![known_migrations()[0]]);
    // Still old: status did not migrate it.
    assert_eq!(
        status(&lab.catalog()).await.unwrap().state,
        SchemaState::NeedsUpgrade
    );
    ClientStore::open(&lab.catalog())
        .await
        .unwrap()
        .close()
        .await;
    let s = status(&lab.catalog()).await.unwrap();
    assert_eq!(s.state, SchemaState::Current);
    assert_eq!(s.copies.len(), 1);
    assert_eq!(s.copies[0].schema, known_migrations()[0]);
}

#[tokio::test]
async fn rollback_puts_the_newest_copy_back_and_sets_the_catalog_aside() {
    use diskx_server::upgrade::{rollback, status, SchemaState};
    let lab = Lab::new();
    older_catalog(&lab, 1).await.close().await;
    ClientStore::open(&lab.catalog())
        .await
        .unwrap()
        .close()
        .await;
    let report = rollback(&lab.catalog(), None).await.unwrap();
    assert_eq!(report.schema, known_migrations()[0]);
    let aside = report.set_aside.expect("the upgraded catalog is set aside");
    assert!(aside.exists());
    assert!(report.installed_from.exists(), "the copy is kept");
    assert_eq!(
        status(&lab.catalog()).await.unwrap().state,
        SchemaState::NeedsUpgrade
    );
    assert_eq!(status(&aside).await.unwrap().state, SchemaState::Current);
}

#[tokio::test]
async fn rollback_without_a_usable_copy_changes_nothing() {
    use diskx_server::upgrade::{rollback, UpgradeError};
    let lab = Lab::new();
    ClientStore::open(&lab.catalog())
        .await
        .unwrap()
        .close()
        .await;
    assert!(matches!(
        rollback(&lab.catalog(), None).await,
        Err(UpgradeError::NoCopy(_))
    ));
    let bogus = lab.path(&format!(
        "catalog.db.pre-migration-{}",
        known_migrations()[0]
    ));
    std::fs::write(&bogus, b"not a database at all, just bytes").unwrap();
    assert!(matches!(
        rollback(&lab.catalog(), None).await,
        Err(UpgradeError::BadCopy { .. })
    ));
    // The catalog is still in place and current.
    let store = ClientStore::open(&lab.catalog()).await.unwrap();
    assert_eq!(store.count().await.unwrap(), 0);
    store.close().await;
}

#[test]
fn released_migrations_never_change() {
    use sha2::{Digest, Sha256};
    let dir = migrations_dir();
    let lock = std::fs::read_to_string(dir.join("CHECKSUMS")).unwrap();
    let locked: std::collections::BTreeMap<String, String> = lock
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| {
            let (sum, name) = l.split_once(char::is_whitespace).unwrap();
            (name.trim().to_owned(), sum.to_owned())
        })
        .collect();
    let mut seen = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|x| x != "sql") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let sum: String = Sha256::digest(std::fs::read(&path).unwrap())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        match locked.get(&name) {
            Some(expected) => assert_eq!(
                &sum, expected,
                "{name} changed after release; add a new migration instead"
            ),
            None => panic!("{name} is not in migrations/CHECKSUMS; add `{sum}  {name}`"),
        }
        seen.push(name);
    }
    for name in locked.keys() {
        assert!(seen.contains(name), "{name} is in CHECKSUMS but missing");
    }
}
