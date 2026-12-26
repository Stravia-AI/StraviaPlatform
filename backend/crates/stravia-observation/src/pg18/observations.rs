//! 只有交互和独立拒绝请求生成分区键。后继记录沿用根键，不能按事件时间重新选分区。
use super::tier_b;
use chrono::{DateTime, NaiveDate, Utc};
use sqlx::PgTransaction;
use stravia_db::DbPool;

type Time = DateTime<Utc>;
type Result<T> = std::result::Result<T, sqlx::Error>;

pub struct ObservationTx(pub(super) PgTransaction<'static>);

#[derive(Clone, Debug)]
pub struct Interaction {
    pub(super) day: NaiveDate,
    pub(super) id: String,
}

#[derive(Clone, Debug)]
pub struct Run {
    pub(super) interaction: Interaction,
    pub(super) id: String,
}

pub struct Rejection {
    pub(super) day: NaiveDate,
    pub(super) id: String,
}

pub struct RejectedRequest<'a> {
    pub id: &'a str,
    pub occurred_at: Time,
    pub method: &'a str,
    pub path: &'a str,
    pub protocol: &'a str,
    pub stage: &'a str,
    pub code: &'a str,
    pub status_code: i64,
    pub debug_enabled: bool,
}

pub enum Backend<'a> {
    Provider {
        id: &'a str,
        name: &'a str,
    },
    Worker {
        id: &'a str,
        name: &'a str,
        engine: &'a str,
    },
}

pub struct Attempt<'a> {
    pub id: &'a str,
    pub turn: &'a str,
    pub target: &'a str,
    pub backend: Backend<'a>,
    pub model: &'a str,
    pub protocol: &'a str,
    pub started_at: Time,
    pub finished_at: Option<Time>,
    pub status: &'a str,
    pub sequence: i64,
}

impl Interaction {
    pub fn partition_day(&self) -> NaiveDate {
        self.day
    }

    pub async fn load(pool: &DbPool, day: NaiveDate, id: &str) -> Result<Self> {
        let id = sqlx::query_scalar(
            "SELECT id FROM interaction_observations WHERE partition_day=$1 AND id=$2",
        )
        .bind(day)
        .bind(id)
        .fetch_one(pool.primary())
        .await?;
        Ok(Self { day, id })
    }
}

impl ObservationTx {
    pub async fn begin(pool: &DbPool) -> Result<Self> {
        Ok(Self(tier_b(pool).await?))
    }
    pub async fn commit(self) -> Result<()> {
        self.0.commit().await
    }

    pub async fn interaction(
        &mut self,
        id: &str,
        principal: &str,
        root: &str,
        run: &str,
        route: &str,
        start: Time,
    ) -> Result<Interaction> {
        let day = start.date_naive();
        sqlx::query("INSERT INTO interaction_observations
            (partition_day,id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
            VALUES ($1,$2,$3,$4,$5,$6,'running',$7,$7)")
            .bind(day).bind(id).bind(principal).bind(root).bind(run).bind(route).bind(start).execute(&mut *self.0).await?;
        Ok(Interaction {
            day,
            id: id.to_owned(),
        })
    }

    pub async fn run(
        &mut self,
        key: &Interaction,
        id: &str,
        protocol: &str,
        route: &str,
        start: Time,
        debug: bool,
    ) -> Result<Run> {
        sqlx::query("INSERT INTO inference_run_observations
            (partition_day,id,interaction_id,ingress_protocol,route_id,status,debug_enabled,started_at,last_active_at)
            VALUES ($1,$2,$3,$4,$5,'running',$6,$7,$7)")
            .bind(key.day).bind(id).bind(&key.id).bind(protocol).bind(route).bind(debug).bind(start).execute(&mut *self.0).await?;
        Ok(Run {
            interaction: key.clone(),
            id: id.to_owned(),
        })
    }

    pub async fn turn(
        &mut self,
        run: &Run,
        id: &str,
        route: &str,
        start: Time,
        sequence: i64,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO model_turn_observations
            (partition_day,id,run_id,interaction_id,route_id,status,started_at,last_event_sequence)
            VALUES ($1,$2,$3,$4,$5,'running',$6,$7)",
        )
        .bind(run.interaction.day)
        .bind(id)
        .bind(&run.id)
        .bind(&run.interaction.id)
        .bind(route)
        .bind(start)
        .bind(sequence)
        .execute(&mut *self.0)
        .await?;
        Ok(())
    }

    pub async fn attempt(&mut self, run: &Run, a: Attempt<'_>) -> Result<()> {
        let (kind, provider, provider_name, worker, worker_name, engine) = match a.backend {
            Backend::Provider { id, name } => ("provider", Some(id), Some(name), None, None, None),
            Backend::Worker { id, name, engine } => {
                ("worker", None, None, Some(id), Some(name), Some(engine))
            }
        };
        sqlx::query("INSERT INTO target_attempt_observations
            (partition_day,id,model_turn_id,run_id,interaction_id,target_id,backend_kind,provider_id,provider_name,
             worker_id,worker_name,engine_id,upstream_model,protocol,started_at,finished_at,status,last_event_sequence)
            SELECT partition_day,$2,id,run_id,interaction_id,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18
            FROM model_turn_observations WHERE partition_day=$1 AND id=$3 AND run_id=$4 AND interaction_id=$5 RETURNING id")
            .bind(run.interaction.day).bind(a.id).bind(a.turn).bind(&run.id).bind(&run.interaction.id).bind(a.target)
            .bind(kind).bind(provider).bind(provider_name).bind(worker).bind(worker_name).bind(engine)
            .bind(a.model).bind(a.protocol).bind(a.started_at).bind(a.finished_at).bind(a.status).bind(a.sequence).fetch_one(&mut *self.0).await?;
        Ok(())
    }

    /// 最后一轮结束时由调用者一并封口；非末轮不应关闭整个交互。
    pub async fn finish(
        &mut self,
        run: &Run,
        turn: &str,
        status: &str,
        at: Time,
        sequence: i64,
    ) -> Result<()> {
        sqlx::query("UPDATE model_turn_observations SET status=$4,finished_at=$5,last_event_sequence=greatest(last_event_sequence,$6)
            WHERE partition_day=$1 AND id=$2 AND run_id=$3 RETURNING id")
            .bind(run.interaction.day).bind(turn).bind(&run.id).bind(status).bind(at).bind(sequence).fetch_one(&mut *self.0).await?;
        sqlx::query("UPDATE inference_run_observations SET status=$3,finished_at=$4,last_active_at=greatest(last_active_at,$4),last_event_sequence=greatest(last_event_sequence,$5)
            WHERE partition_day=$1 AND id=$2 RETURNING id")
            .bind(run.interaction.day).bind(&run.id).bind(status).bind(at).bind(sequence).fetch_one(&mut *self.0).await?;
        sqlx::query("UPDATE interaction_observations SET status=$3,last_active_at=greatest(last_active_at,$4),last_event_sequence=greatest(last_event_sequence,$5)
            WHERE partition_day=$1 AND id=$2 RETURNING id")
            .bind(run.interaction.day).bind(&run.interaction.id).bind(status).bind(at).bind(sequence).fetch_one(&mut *self.0).await?;
        Ok(())
    }

    pub async fn reject(&mut self, r: RejectedRequest<'_>) -> Result<Rejection> {
        let day = r.occurred_at.date_naive();
        sqlx::query("INSERT INTO rejected_request_observations
            (partition_day,id,occurred_at,method,path,ingress_protocol,stage,code,status_code,debug_enabled,last_event_sequence)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,0)")
            .bind(day).bind(r.id).bind(r.occurred_at).bind(r.method).bind(r.path).bind(r.protocol).bind(r.stage).bind(r.code).bind(r.status_code).bind(r.debug_enabled).execute(&mut *self.0).await?;
        Ok(Rejection {
            day,
            id: r.id.to_owned(),
        })
    }
}
