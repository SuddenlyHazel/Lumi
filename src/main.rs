//! Lumi's only executable. SmolVM starts the same file in its internal boot mode.
use crate::identity::MachineId;
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

// Rust 1.97's rustfmt skips modules declared inside cfg_select!.
cfg_if::cfg_if! {
    if #[cfg(feature = "microvm")] {
        mod agent;
        mod connections;
        mod gateway;
        mod machines;
        mod monitor;
        mod operations;
        mod network;
        mod proxy;
        mod vm;

        fn print_vm_status() {
            println!("SmolVM {} · {}", smolvm::VERSION, vm::status());
        }
    } else {
        fn print_vm_status() {
            println!("SmolVM disabled in this build");
        }
    }
}

mod auth;
mod hosting;
mod http;
mod identity;
mod mcp;
mod oidc;
mod ports;
mod prelude;
#[cfg(any(test, feature = "microvm"))]
mod project_error;
mod repository;
mod services;
mod store;
mod telemetry;
mod usage;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Folder holding the workspace database, VM disks and shared tools.
    #[arg(long, global = true, env = "LUMI_DATA_DIR", default_value = ".lumi")]
    data_dir: PathBuf,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Serve Lumi locally or behind a trusted HTTPS proxy.
    Serve {
        /// Local port (default 7842). For hosted access use LUMI_BIND.
        #[arg(long)]
        port: Option<u16>,
    },
    /// Serve project tools for a single project on standard input/output.
    Mcp {
        #[arg(long)]
        project: MachineId,
    },
    /// Check local capabilities without starting a VM or calling a model.
    Doctor,
    #[cfg(feature = "microvm")]
    #[command(flatten)]
    Vm(vm::cli::Command),
}

/// Only the host services need a workspace, telemetry and a Tokio runtime.
/// Keep worker startup synchronous, including SmolVM’s internal boot commands.
fn run_service<F: Future<Output = Result<()>>>(
    data_dir: &Path,
    serve: impl FnOnce(store::Workspace) -> F,
) -> Result<()> {
    let _telemetry = telemetry::init()?;
    let site = store::Workspace::open(data_dir)?;
    tokio::runtime::Runtime::new()?.block_on(serve(site))
}

fn main() -> Result<ExitCode> {
    let Cli { command, data_dir } = Cli::parse();
    match command {
        Action::Serve { port } => {
            let config = hosting::Config::load(port)?;
            run_service(&data_dir, |site| http::serve(site, config))?
        }
        Action::Mcp { project } => run_service(&data_dir, |site| mcp::serve(site, project))?,
        Action::Doctor => {
            println!(
                "Lumi {} · SQLite {}",
                env!("CARGO_PKG_VERSION"),
                rusqlite::version()
            );
            print_vm_status();
        }
        #[cfg(feature = "microvm")]
        Action::Vm(command) => return command.run(),
    }
    Ok(ExitCode::SUCCESS)
}
