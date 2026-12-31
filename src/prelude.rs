//! Shared project types, error helpers and serialization. Keep runtime and
//! framework imports explicit in the modules that use them.
pub(crate) use crate::{MachineId, store::Workspace};
pub(crate) use anyhow::{Context, Result, bail, ensure};
pub(crate) use serde::{Deserialize, Serialize};
pub(crate) use serde_json::{Value, json};
