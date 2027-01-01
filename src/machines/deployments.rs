//! Collect typed progress from a guest. The host alone decides whether a
//! deployment succeeded and whether the previous release is still available.
use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Event {
    stage: String,
    status: String,
    reason: Option<String>,
    exit_code: Option<i32>,
    output: Option<String>,
}

impl Event {
    // Only fixed codes may enter the summaries that Pi can read. In
    // particular never use a guest exception or stderr as the reason.
    fn parse(value: Value, allowed: &[&str]) -> Result<Self> {
        let event: Self = serde_json::from_value(value)?;
        ensure!(
            allowed.contains(&event.stage.as_str())
                && matches!(event.status.as_str(), "running" | "succeeded" | "failed")
                && matches!(
                    event.reason.as_deref(),
                    None | Some(
                        "source_missing"
                            | "invalid_manifest"
                            | "build_failed"
                            | "missing_artifact"
                            | "package_failed"
                            | "install_failed"
                            | "start_failed"
                            | "job_failed"
                            | "service_unavailable"
                            | "http_failed"
                            | "timeout"
                    )
                ),
            "Unexpected deployment progress."
        );
        Ok(event)
    }
}

impl Pool {
    pub(super) async fn stage(
        &self,
        project: MachineId,
        attempt: &str,
        stage: &'static str,
        status: &'static str,
    ) -> Result<()> {
        let attempt = attempt.to_owned();
        self.storage(move |site| {
            site.record_stage(project, &attempt, stage, status, None, None, None)
        })
        .await
    }

    pub(super) async fn deploy_invoke(
        &self,
        project: MachineId,
        attempt: &str,
        id: MachineId,
        op: Operation,
        input: Value,
    ) -> Result<Vec<u8>> {
        let allowed: &[&str] = match op {
            Operation::Export => &["build", "package"],
            Operation::Release if input["test"] == true => {
                &["install", "start", "services", "http"]
            }
            Operation::Release => &["install", "start", "services"],
            _ => bail!("Invalid deployment operation."),
        };
        let site = self.0.site.clone();
        let root = self.root(id).await?.clone();
        let attempt = attempt.to_owned();
        command(id, op.into(), move || {
            let mut remaining = allowed.iter();
            let mut current = None;
            let response = vm::call_progress(&root, id, op, input, |value| {
                let event = Event::parse(value, allowed)?;
                if event.status == "running" {
                    ensure!(current.is_none(), "Overlapping deployment stages.");
                    current = remaining.next().copied();
                }
                ensure!(
                    current == Some(event.stage.as_str()),
                    "Unexpected deployment stage."
                );
                if event.status == "succeeded" {
                    current = None;
                }
                site.record_stage(
                    project,
                    &attempt,
                    &event.stage,
                    &event.status,
                    event.reason.as_deref(),
                    event.exit_code,
                    event.output.as_deref(),
                )?;
                ensure!(
                    event.status != "failed",
                    "Guest reported deployment failure."
                );
                Ok(())
            })?;
            ensure!(
                current.is_none() && remaining.len() == 0,
                "Incomplete deployment checks."
            );
            Ok(response)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_cannot_authorize_release_or_smuggle_logs_into_reasons() -> Result<()> {
        let allowed = &["install", "start"];
        for bad in [
            json!({"stage":"activate","status":"succeeded"}),
            json!({"stage":"install","status":"failed","reason":"private output"}),
            json!({"stage":"start","status":"succeeded","availability":"live"}),
        ] {
            assert!(Event::parse(bad, allowed).is_err());
        }
        let good = Event::parse(
            json!({
                "stage":"install","status":"failed","reason":"install_failed",
                "exitCode":22,"output":"private output"
            }),
            allowed,
        )?;
        assert_eq!(good.exit_code, Some(22));
        Ok(())
    }
}
