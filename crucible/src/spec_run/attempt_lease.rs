use super::*;

const LIVE_ATTEMPT_LEASE_MS: u64 = 60 * 60 * 1_000;
const LIVE_ATTEMPT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

pub(super) fn with_attempt_execution_lease<T>(
    db_path: &Path,
    registration: &crate::run_store::ledger::AttemptRegistration,
    operation: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let claimed = crate::run_store::ledger::claim_registered_attempt(
        db_path,
        registration,
        LIVE_ATTEMPT_LEASE_MS,
    )?;
    if !claimed.execution_claimed {
        anyhow::bail!(
            "attempt {} is already claimed or terminal ({})",
            registration.identity.attempt_id,
            claimed.status
        )
    }

    thread::scope(|scope| {
        let (stop_sender, stop_receiver) = mpsc::sync_channel(1);
        let heartbeat = thread::Builder::new()
            .name("crucible-attempt-heartbeat".to_string())
            .spawn_scoped(scope, move || -> anyhow::Result<()> {
                loop {
                    match stop_receiver.recv_timeout(LIVE_ATTEMPT_HEARTBEAT_INTERVAL) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if !crate::run_store::ledger::renew_attempt_execution(
                                db_path,
                                registration,
                                LIVE_ATTEMPT_LEASE_MS,
                            )? {
                                anyhow::bail!(
                                    "attempt {} execution lease expired before work completed",
                                    registration.identity.attempt_id
                                )
                            }
                        }
                    }
                }
            })
            .context("spawning attempt execution heartbeat")?;

        let operation_result = operation();
        let _ = stop_sender.send(());
        let heartbeat_result = match heartbeat.join() {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!("attempt execution heartbeat panicked")),
        };
        match (operation_result, heartbeat_result) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), Ok(())) => Err(error),
            (Ok(_), Err(error)) => Err(error),
            (Err(error), Err(heartbeat_error)) => {
                Err(error.context(format!("attempt heartbeat failed: {heartbeat_error}")))
            }
        }
    })
}
