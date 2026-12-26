//! Shared by the tests that start a node again on a stopped one's data dir.

use std::path::Path;
use std::time::Duration;

/// Starts a node again on the data dir of one just stopped, on the same
/// configured port. The old socket may not be released yet when `stop()`
/// returns, or a child process forked by a parallel test may still hold the
/// inherited fd (macOS has no atomic SOCK_CLOEXEC): iroh's "Failed to bind
/// sockets", which stitch-net passes on as the string in `Net(String)`
/// (there is no finer type to match). Only that is retried, for 10 s, on the
/// same port (the peers know the node by it); any other error panics at once.
pub async fn restart(data: &Path) -> stitch_node::NodeHandle {
  let deadline = std::time::Instant::now() + Duration::from_secs(10);
  let mut retries = 0;
  loop {
    match stitch_node::start(data).await {
      Ok(node) => return node,
      Err(e @ stitch_node::Error::Net(stitch_net::Error::Net(_)))
        if e.to_string().contains("Failed to bind sockets") =>
      {
        if std::time::Instant::now() >= deadline {
          panic!("the port stayed taken after {retries} retries: {e:?}");
        }
        retries += 1;
        eprintln!("restart: port still taken ({e:?}); retry {retries}");
        tokio::time::sleep(Duration::from_millis(100)).await;
      }
      Err(e) => panic!("the node would not start again: {e:?}"),
    }
  }
}
