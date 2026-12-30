use super::{Cli, Client, Reply, Request, Result};

#[derive(clap::Subcommand, serde::Serialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub(super) enum Action {
  /// Declare an opaque allocation, initially protected (unknown activity).
  Register {
    id: String,
    #[arg(long)]
    owner: String,
    #[arg(long)]
    bytes: u64,
  },
  /// Acquire an exclusive, non-expiring lease. Prints the token needed by idle.
  Lease { id: String },
  /// Attest all use has stopped. Supply the lease token except after registration.
  Idle {
    id: String,
    #[arg(long)]
    token: Option<u64>,
    #[arg(long)]
    bytes: Option<u64>,
  },
  /// Rank declared allocations; never publishes events. Simulate a byte shortfall.
  Plan {
    #[arg(long, default_value_t = 0)]
    pressure_bytes: u64,
  },
  /// User only: ask one subscribed owner (can wake it and spend its budget).
  Ask {
    id: String,
    #[arg(long, default_value_t = 0)]
    pressure_bytes: u64,
  },
}

pub(super) fn run(cli: &Cli, action: &Action) -> Result<()> {
  let request = Request::Storage {
    input: serde_json::to_string(action)?,
  };
  let dir = super::data_dir(cli)?;
  let reply =
    super::runtime()?.block_on(async { Client::connect(&dir).await?.request(&request).await })?;
  let Reply::Lines(lines) = reply else {
    return Err("unexpected storage reply".into());
  };
  let value: serde_json::Value = serde_json::from_str(lines.first().ok_or("empty storage reply")?)?;
  println!("{}", serde_json::to_string_pretty(&value)?);
  Ok(())
}
