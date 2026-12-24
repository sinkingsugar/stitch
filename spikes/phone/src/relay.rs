//! A usbmuxd relay in this process, to break the link on purpose: `cut`
//! closes every connection through it, `stall` stops moving bytes. Near to
//! an unplugged cable, but not the same: usbmuxd still sees the device.

use std::{
  net::SocketAddr,
  sync::{Arc, Mutex},
};

use idevice::usbmuxd::UsbmuxdAddr;
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  net::{TcpListener, UnixStream},
  sync::watch,
  task::JoinHandle,
};

use crate::device::Result;

pub struct Relay {
  addr: SocketAddr,
  stalled: watch::Sender<bool>,
  pipes: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

async fn pump(
  mut from: impl AsyncReadExt + Unpin,
  mut to: impl AsyncWriteExt + Unpin,
  mut stalled: watch::Receiver<bool>,
) {
  let mut buf = vec![0; 64 * 1024];
  while let Ok(n @ 1..) = from.read(&mut buf).await {
    if stalled.wait_for(|s| !s).await.is_err() || to.write_all(&buf[..n]).await.is_err() {
      return;
    }
  }
}

impl Relay {
  pub async fn start() -> Result<Self> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (stalled, watch) = watch::channel(false);
    let pipes = Arc::new(Mutex::new(Vec::new()));
    let all = pipes.clone();
    tokio::spawn(async move {
      while let Ok((near, _)) = listener.accept().await {
        let Ok(far) = UnixStream::connect(UsbmuxdAddr::SOCKET_FILE).await else {
          continue;
        };
        let _ = near.set_nodelay(true);
        let (near_read, near_write) = near.into_split();
        let (far_read, far_write) = far.into_split();
        let mut all = all.lock().unwrap();
        all.push(tokio::spawn(pump(near_read, far_write, watch.clone())));
        all.push(tokio::spawn(pump(far_read, near_write, watch.clone())));
      }
    });
    Ok(Self {
      addr,
      stalled,
      pipes,
    })
  }

  pub fn usbmuxd(&self) -> UsbmuxdAddr {
    UsbmuxdAddr::TcpSocket(self.addr)
  }

  pub fn cut(&self) {
    for pipe in self.pipes.lock().unwrap().drain(..) {
      pipe.abort();
    }
  }

  pub fn stall(&self, on: bool) {
    self.stalled.send_replace(on);
  }
}
