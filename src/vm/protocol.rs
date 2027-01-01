//! Contract between the host and the hidden `_machine` subcommand.
use crate::network;
use anyhow::{Result, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{BufRead, Read};

#[derive(strum::IntoStaticStr, Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
#[strum(serialize_all = "kebab-case")]
pub enum Operation {
    Boot,
    Offline,
    BootRelease,
    DiscardRelease,
    BootTest,
    DiscardTest,
    Checkpoint,
    Fork,
    DiscardFork,
    CheckRecovery,
    Reconcile,
    ReconcileTests,
    Pause,
    Stop,
    StopRunning,
    Agent,
    InstallPackages,
    ReadGit,
    Sync,
    Restore,
    Export,
    Release,
    Serve,
    Check,
    Status,
    Services,
    Inspect,
    Logs,
}

// Contains the one-boot handshake values. Keep them out of Debug output.
#[derive(Serialize, Deserialize)]
pub struct BootReceipt {
    pub port: u16,
    pub network: network::Route,
}

/// Deployment helpers write one event per line, followed by the same JSON
/// receipt as a non-streaming call. Its first key is always "commit". Keep
/// the potentially large base64 Git bundle intact for the publication code.
pub(super) fn read_progress(
    mut output: impl BufRead,
    mut event: impl FnMut(Value) -> Result<()>,
) -> Result<Vec<u8>> {
    // The guest sends at most 64 KiB of output. Escaping a control character
    // in JSON can expand one byte to six.
    const MAX_EVENT: u64 = 512 * 1024;
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = output
            .by_ref()
            .take(MAX_EVENT + 1)
            .read_until(b'\n', &mut line)?;
        ensure!(n > 0, "Missing deployment receipt");
        if line.starts_with(br#"{"commit":"#) {
            output.read_to_end(&mut line)?;
            return Ok(line);
        }
        ensure!(n <= MAX_EVENT as usize, "Deployment event too large");
        event(
            serde_json::from_slice(&line)
                .map_err(|_| anyhow::anyhow!("Invalid deployment event"))?,
        )?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MachineId;
    use crate::vm::cli::Command;
    use crate::{Action, Cli};
    use clap::Parser;
    use std::io::BufReader;

    #[test]
    fn deployment_events_survive_fragmented_reads_and_large_bundles() {
        let receipt = format!(
            r#"{{"commit": "abc", "bundle": "{}"}}"#,
            "A".repeat(600_000)
        );
        let output = format!(
            "{{\"stage\": \"build\", \"status\": \"running\"}}\n\
             {{\"stage\": \"build\", \"status\": \"succeeded\", \"output\": \"line\\nbreak\"}}\n{receipt}\n"
        );
        let mut events = vec![];
        let bytes = read_progress(BufReader::with_capacity(7, output.as_bytes()), |event| {
            events.push(event);
            Ok(())
        })
        .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["status"], "running");
        assert_eq!(events[1]["output"], "line\nbreak");
        assert_eq!(bytes, format!("{receipt}\n").as_bytes());
    }

    #[test]
    fn reject_missing_receipts_and_oversized_or_malformed_events_privately() {
        for input in [
            String::from("{\"stage\":\"install\"}\n"),
            String::from("private details\n"),
            format!(
                "{{\"stage\":\"build\",\"output\":\"private {}\"}}\n{{\"commit\":\"abc\"}}\n",
                "x".repeat(512 * 1024)
            ),
        ] {
            let err = read_progress(input.as_bytes(), |_| Ok(())).unwrap_err();
            assert!(!err.to_string().contains("private"));
        }
    }

    #[test]
    fn every_worker_argument_round_trips_through_the_cli() {
        let id = MachineId::ephemeral();
        for &op in Operation::value_variants() {
            let args = ["lumi", "_machine", &id.to_string(), op.into()];
            let Action::Vm(Command::Machine { id: parsed, action }) =
                Cli::try_parse_from(args).unwrap().command
            else {
                panic!("Expected the internal machine subcommand");
            };
            assert_eq!(parsed, id);
            assert_eq!(action, op);
        }
    }

    #[test]
    fn boot_requires_both_ports_and_handshake_values() {
        let value = serde_json::json!({
            "port": 1234,
            "network": {"port": 2345, "client": "hello", "server": "ready"}
        });
        let receipt: BootReceipt = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(receipt).unwrap(), value);
        for path in [
            "/port",
            "/network/port",
            "/network/client",
            "/network/server",
        ] {
            let mut broken = value.clone();
            *broken.pointer_mut(path).unwrap() = serde_json::Value::Null;
            assert!(serde_json::from_value::<BootReceipt>(broken).is_err());
        }
    }
}
