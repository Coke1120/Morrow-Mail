#![forbid(unsafe_code)]

use morrow_updater_policy::{
    execution::{
        execute_signed_update, recover_interrupted_swap, ExecutionOutcome, ExecutionRequest,
        ExecutionStatus, HealthStatus,
    },
    manifest::{TrustedKey, PRODUCTION_KEY},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{fs, io, path::PathBuf};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HealthExpectation {
    healthy: bool,
    reason: Option<String>,
    verify_relative_file: Option<String>,
    expected_content: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", rename_all_fields = "camelCase")]
enum Command {
    Execute {
        target: PathBuf,
        artifact_source: PathBuf,
        manifest_bytes: Vec<u8>,
        signature: String,
        key: Option<Vec<u8>>,
        platform: String,
        arch: String,
        current_version: String,
        expected_version: Option<String>,
        highest_accepted_version: Option<String>,
        interrupt_after_bytes: Option<u64>,
        health: Box<HealthExpectation>,
    },
    Recover {
        target: PathBuf,
        staging: PathBuf,
        platform: String,
    },
}

fn outcome_json(outcome: ExecutionOutcome) -> Value {
    let status = match outcome.status {
        ExecutionStatus::Installed => "installed",
        ExecutionStatus::InterruptedStaging => "interrupted-staging",
        ExecutionStatus::RolledBack => "rolled-back",
        ExecutionStatus::RecoveredRollback => "recovered-rollback",
    };
    json!({
        "ok": true,
        "status": status,
        "version": outcome.version,
        "stagingDir": outcome.staging_dir,
        "targetDir": outcome.target_dir,
        "backupDir": outcome.backup_dir,
        "bytesWritten": outcome.bytes_written,
        "reason": outcome.reason,
    })
}

fn run_command(cmd: Command) -> Value {
    let result = match cmd {
        Command::Execute {
            target,
            artifact_source,
            manifest_bytes,
            signature,
            key,
            platform,
            arch,
            current_version,
            expected_version,
            highest_accepted_version,
            interrupt_after_bytes,
            health,
        } => {
            let parsed_key = key.map(|der| {
                TrustedKey::from_ed25519_spki(&der).expect("valid fixture Ed25519 SPKI")
            });
            let trusted_key = parsed_key.as_ref().unwrap_or(&PRODUCTION_KEY);
            execute_signed_update(
                &ExecutionRequest {
                    target: &target,
                    artifact_source: &artifact_source,
                    manifest_bytes: &manifest_bytes,
                    signature: &signature,
                    trusted_key,
                    platform: &platform,
                    arch: &arch,
                    current_version: &current_version,
                    expected_version: expected_version.as_deref(),
                    highest_accepted_version: highest_accepted_version.as_deref(),
                    interrupt_after_bytes,
                },
                |installed_target, _| {
                    if let (Some(rel), Some(expected)) = (
                        health.verify_relative_file.as_deref(),
                        health.expected_content.as_deref(),
                    ) {
                        let actual = fs::read_to_string(installed_target.join(rel))
                            .unwrap_or_else(|e| format!("read-error:{e}"));
                        if actual != expected {
                            return HealthStatus::Unhealthy(format!(
                                "installed-content-mismatch:{actual}"
                            ));
                        }
                    }
                    if health.healthy {
                        HealthStatus::Healthy
                    } else {
                        HealthStatus::Unhealthy(
                            health
                                .reason
                                .clone()
                                .unwrap_or_else(|| "health-check-failed".to_owned()),
                        )
                    }
                },
            )
        }
        Command::Recover {
            target,
            staging,
            platform,
        } => recover_interrupted_swap(&target, &staging, &platform),
    };

    match result {
        Ok(outcome) => outcome_json(outcome),
        Err(err) => json!({
            "ok": false,
            "error": err.to_string(),
            "code": err.code,
        }),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cmd: Command = serde_json::from_reader(io::BufReader::new(io::stdin().lock()))?;
    let out = run_command(cmd);
    serde_json::to_writer(io::stdout().lock(), &out)?;
    Ok(())
}
