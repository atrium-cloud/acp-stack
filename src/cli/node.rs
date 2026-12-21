use clap::Subcommand;

use crate::error::{Result, StackError};
use crate::fs_util::home_dir;
use crate::runtime::node_runtime::{self, NodeRuntimeStatus};

#[derive(Debug, Subcommand)]
pub enum NodeCommand {
    /// Install the managed Node.js runtime unless a release on its major line is present.
    Ensure,
}

pub(super) fn run_node_command(command: NodeCommand) -> Result<()> {
    match command {
        NodeCommand::Ensure => run_ensure(),
    }
}

/// The ensure `acps init` runs before its agent install, on its own, so a provisioning step can
/// leave that later ensure a local check. Needs only HOME: no config and no state database.
fn run_ensure() -> Result<()> {
    let home = home_dir()?;
    let present = node_runtime::installed_version(&home).is_some();
    match node_runtime::ensure_ahead(&home)? {
        NodeRuntimeStatus::Ready { version } if present => {
            println!("managed Node.js {version} already present");
            Ok(())
        }
        NodeRuntimeStatus::Ready { version } => {
            println!("managed Node.js {version} installed");
            Ok(())
        }
        NodeRuntimeStatus::Unsupported { reason } => {
            Err(StackError::NodeRuntimeInstallFailed { reason })
        }
        NodeRuntimeStatus::NotReady => Err(StackError::NodeRuntimeInstallFailed {
            reason: "no managed release is present after the install".to_owned(),
        }),
    }
}
