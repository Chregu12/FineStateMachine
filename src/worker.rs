use sqlx::PgPool;
use uuid::Uuid;
use rand::Rng;
use anyhow::Result;

pub async fn run_worker(pool: PgPool) {
    loop {
        // A unique token per run for leasing
        let worker_lease_token = Uuid::new_v4();

        match claim_and_process_tasks(&pool, worker_lease_token).await {
            Ok(count) => {
                if count == 0 {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
            }
            Err(e) => {
                eprintln!("Worker error: {}", e);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    }
}

async fn claim_and_process_tasks(pool: &PgPool, token: Uuid) -> Result<usize> {
    // 1. Claim Query with SKIP LOCKED
    let tasks = sqlx::query!(
        r#"
        UPDATE outbox 
        SET locked_at = NOW(), 
            locked_by = $1, 
            attempts = attempts + 1
        WHERE id IN (
            SELECT id FROM outbox
            WHERE published_at IS NULL 
              AND failed_at IS NULL
              AND (locked_at IS NULL OR locked_at < NOW() - INTERVAL '5 minutes')
              AND next_retry_at <= NOW()
            ORDER BY next_retry_at ASC
            FOR UPDATE SKIP LOCKED 
            LIMIT 5
        ) 
        RETURNING id, event_type, payload, attempts
        "#,
        token
    )
    .fetch_all(pool)
    .await?;

    let count = tasks.len();

    for task in tasks {
        let attempts = task.attempts.unwrap_or(0);

        // 2. Dead-Letter Guard
        if attempts >= 20 {
            sqlx::query!(
                "UPDATE outbox SET failed_at = NOW(), locked_at = NULL, locked_by = NULL WHERE id = $1",
                task.id
            )
            .execute(pool)
            .await?;
            continue;
        }

        // 3. Dispatching
        match perform_dispatch(&task.event_type, &task.payload).await {
            Ok(_) => {
                sqlx::query!(
                    r#"
                    UPDATE outbox 
                    SET published_at = NOW(), 
                        locked_at = NULL, 
                        locked_by = NULL 
                    WHERE id = $1 AND locked_by = $2
                    "#,
                    task.id,
                    token
                )
                .execute(pool)
                .await?;
            }
            Err(e) => {
                let jitter = rand::thread_rng().gen_range(0..10);
                let backoff_secs = (2u64.pow(attempts as u32) + jitter).min(3600) as f64;

                sqlx::query!(
                    r#"
                    UPDATE outbox 
                    SET next_retry_at = NOW() + make_interval(secs => $1), 
                        locked_at = NULL, 
                        locked_by = NULL, 
                        last_error = $2
                    WHERE id = $3 AND locked_by = $4
                    "#,
                    backoff_secs,
                    e.to_string(),
                    task.id,
                    token
                )
                .execute(pool)
                .await?;
            }
        }
    }

    Ok(count)
}

async fn perform_dispatch(event_type: &str, payload: &serde_json::Value) -> Result<()> {
    println!("Worker: Dispatching event {} with payload {:?}", event_type, payload);
    // Real integration logic would go here
    Ok(())
}
