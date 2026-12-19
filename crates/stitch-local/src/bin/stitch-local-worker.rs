//! The worker process on its own, for this crate's tests (the node runs
//! the same as `stitch internal local-worker`).

fn main() {
  std::process::exit(stitch_local::worker::worker_main());
}
