//! Contract between the host and the hidden `_machine` subcommand.
use crate::network;
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

#[derive(strum::IntoStaticStr, Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
#[strum(serialize_all = "kebab-case")]
pub enum Operation {
    Boot,
    Offline,
    BootRelease,
    DiscardRelease,
    Checkpoint,
    Fork,
    DiscardFork,
    CheckRecovery,
    Reconcile,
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
}

// Contains the one-boot handshake values. Keep them out of Debug output.
#[derive(Serialize, Deserialize)]
pub struct BootReceipt {
    pub port: u16,
    pub network: network::Route,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MachineId;
    use crate::vm::cli::Command;
    use crate::{Action, Cli};
    use clap::Parser;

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
