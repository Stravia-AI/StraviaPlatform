//! 仅在空目标刚装好基线时捕获目录定义。保留主键、唯一性及排斥约束；
//! 分区由父表递归重建。失败目标不可复用，绝不向已有部署应用这些 DDL。
use crate::{DbPool, MigrationStage, Pg, Progress, exec, workers};
use anyhow::{Context, Result};

use std::collections::BTreeMap;

type Jobs = BTreeMap<&'static str, Vec<String>>;

#[cfg(test)]
#[tokio::test]
#[ignore = "requires isolated PostgreSQL 18"]
async fn restored_catalog_matches_baseline() -> Result<()> {
    use crate::{PgPoolConfig, Safe, mapping};
    use std::sync::atomic::AtomicBool;
    async fn catalog(db: &mut Pg) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar(Safe("SELECT indexdef FROM pg_indexes WHERE schemaname=current_schema()
            UNION ALL SELECT format('%s:%s:%s:%s',conrelid::regclass,conname,pg_get_constraintdef(oid),convalidated)
            FROM pg_constraint WHERE connamespace=quote_ident(current_schema())::regnamespace ORDER BY 1")).fetch_all(db).await?)
    }
    let cluster = stravia_db::test_harness::LocalPg18Cluster::start()?;
    let pool = DbPool::connect(PgPoolConfig::server(cluster.admin_url())).await?;
    stravia_db::apply_ce_baseline(&pool).await?;
    let mut db = pool.direct().acquire().await?;
    let before = catalog(&mut db).await?;
    let tables = mapping::SAME
        .split_whitespace()
        .chain(mapping::MERGED.split_whitespace())
        .collect::<Vec<_>>();
    let ddl = Deferred::take(&mut db, &tables).await?;
    assert!(catalog(&mut db).await?.len() < before.len());
    ddl.restore(
        &pool,
        &mut db,
        &mut Progress::new(&AtomicBool::new(false), |_| {}),
    )
    .await?;
    let after = catalog(&mut db).await?;
    assert_eq!(before.len(), after.len());
    for (a, b) in before.iter().zip(after) {
        assert_eq!(*a, b);
    }
    Ok(())
}
pub struct Deferred {
    indexes: Jobs,
    add: Jobs,
    validate: Jobs,
    empty_tables: Vec<(String, String)>,
}
impl Deferred {
    pub async fn take(db: &mut Pg, tables: &[&'static str]) -> Result<Self> {
        let mut result = Self {
            indexes: Jobs::new(),
            add: Jobs::new(),
            validate: Jobs::new(),
            empty_tables: Vec::new(),
        };
        let fks:Vec<(String,String,String)>=sqlx::query_as("SELECT c.relname::text,quote_ident(k.conname),pg_get_constraintdef(k.oid) FROM pg_constraint k JOIN pg_class c ON c.oid=k.conrelid WHERE c.relnamespace=quote_ident(current_schema())::regnamespace AND k.contype='f' AND k.conparentid=0 AND NOT c.relispartition ORDER BY k.oid").fetch_all(&mut *db).await?;
        let indexes:Vec<(String,String,String)>=sqlx::query_as("SELECT c.relname::text,quote_ident(i.relname),pg_get_indexdef(i.oid) FROM pg_index x JOIN pg_class c ON c.oid=x.indrelid JOIN pg_class i ON i.oid=x.indexrelid WHERE c.relnamespace=quote_ident(current_schema())::regnamespace AND NOT c.relispartition AND NOT x.indisunique AND NOT x.indisexclusion ORDER BY i.oid").fetch_all(&mut *db).await?;
        for (name, key, def) in fks {
            anyhow::ensure!(
                name.bytes()
                    .all(|c| c.is_ascii_lowercase() || c == b'_' || c.is_ascii_digit()),
                "unexpected FK table"
            );
            exec(db, format!("ALTER TABLE {name} DROP CONSTRAINT {key}"))
                .await
                .with_context(|| crate::at_table("dropping references for", &name))?;
            if let Some(&table) = tables.iter().find(|&&t| t == name) {
                result.add.entry(table).or_default().push(format!(
                    "ALTER TABLE {table} ADD CONSTRAINT {key} {def} NOT VALID"
                ));
                result
                    .validate
                    .entry(table)
                    .or_default()
                    .push(format!("ALTER TABLE {table} VALIDATE CONSTRAINT {key}"));
            } else {
                // 基线新增空表也会阻挡被引用表 TRUNCATE；恢复时直接校验空表。
                let sql = format!("ALTER TABLE {name} ADD CONSTRAINT {key} {def}");
                result.empty_tables.push((name, sql));
            }
        }
        for (name, key, def) in indexes {
            if let Some(&table) = tables.iter().find(|&&t| t == name) {
                exec(db, format!("DROP INDEX {key}"))
                    .await
                    .with_context(|| crate::at_table("dropping index for", table))?;
                result
                    .indexes
                    .entry(table)
                    .or_default()
                    .push(def.replacen(" ON ONLY ", " ON ", 1));
            }
        }
        Ok(result)
    }
    pub async fn restore(
        self,
        pool: &DbPool,
        db: &mut Pg,
        progress: &mut Progress<'_>,
    ) -> Result<()> {
        run(pool, db, self.indexes, MigrationStage::Index, progress).await?;
        // ADD 在两侧取强锁，串行注册后再按子表并行校验，避免交叉引用死锁。
        for (table, statements) in self.add {
            progress.emit(MigrationStage::ValidateFk, 0, None, table)?;
            exec(db, statements.join(";"))
                .await
                .with_context(|| crate::at_table("restoring references for", table))?;
        }
        for (table, sql) in self.empty_tables {
            progress.check()?;
            exec(db, sql)
                .await
                .with_context(|| crate::at_table("restoring references for", &table))?;
        }
        run(
            pool,
            db,
            self.validate,
            MigrationStage::ValidateFk,
            progress,
        )
        .await
    }
}
pub async fn analyze(
    pool: &DbPool,
    db: &mut Pg,
    tables: &[&'static str],
    progress: &mut Progress<'_>,
) -> Result<()> {
    run(
        pool,
        db,
        tables
            .iter()
            .map(|&table| (table, vec![format!("ANALYZE {table}")]))
            .collect(),
        MigrationStage::Analyze,
        progress,
    )
    .await
}
async fn run(
    pool: &DbPool,
    db: &mut Pg,
    jobs: Jobs,
    stage: MigrationStage,
    progress: &mut Progress<'_>,
) -> Result<()> {
    let total = jobs.len() as u64;
    progress.emit(stage, 0, Some(total), "PostgreSQL")?;
    let done = workers(
        (pool, db),
        crate::lock_parallelism(pool).await?,
        jobs,
        progress,
        stage,
        total,
        move |(table, sql), stop, db| {
            Box::pin(async move {
                for stmt in sql {
                    crate::copy::check(&stop)?;
                    exec(db, stmt)
                        .await
                        .with_context(|| crate::at_table(format!("{stage:?}"), table))?;
                }
                Ok((table, table))
            })
        },
    )
    .await?;
    if let Some(&table) = done.last() {
        progress.emit(stage, total, Some(total), table)?;
    }
    Ok(())
}
