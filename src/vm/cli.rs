//! VM commands share Lumi's top-level CLI so workers can start the same executable.
use super::Operation;
use crate::MachineId;
use anyhow::Result;
use clap::Subcommand;
use std::{path::PathBuf, process::ExitCode};

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Boot an isolated guest and initialize the coding agent offline.
    VmSmoke,
    #[command(name = "_machine", hide = true)]
    Machine { id: MachineId, action: Operation },
    #[command(name = "_boot-vm", hide = true)]
    Boot { config: PathBuf },
    #[command(name = "_boot-vm-owned", hide = true)]
    BootOwned { config: PathBuf, token: String },
}

impl Command {
    pub(crate) fn run(self) -> Result<ExitCode> {
        match self {
            Self::VmSmoke => super::smoke()?,
            Self::Machine { id, action } => return super::operation(id, action),
            Self::Boot { config } => smolvm::internal_boot::run(config)?,
            Self::BootOwned { config, token } => smolvm::internal_boot::run_owned(config, token)?,
        }
        Ok(ExitCode::SUCCESS)
    }
}
