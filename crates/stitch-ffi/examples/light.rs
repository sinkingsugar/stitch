#[cfg(all(unix, not(any(target_os = "ios", target_os = "visionos"))))]
fn main() -> Result<(), &'static str> {
  stitch_node::light::trial()
}
#[cfg(any(not(unix), target_os = "ios", target_os = "visionos"))]
fn main() {
  panic!("Desktop Unix only")
}
