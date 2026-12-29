//! On-demand CPU and disk accounting. Only aggregate metrics and shell thread IDs leave the host.
use crate::{
  api::Reply,
  node::{Question, Shared},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
  collections::HashMap,
  sync::Arc,
  time::{Duration, Instant},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Hot {
  thread: String,
  cpu: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Sample {
  cores: u32,
  busy: f64,
  daemon: f64,
  children: f64,
  working: usize,
  top: Vec<Hot>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  disk: Option<crate::transfer::DiskSpace>,
}

#[derive(Default)]
pub(crate) struct Monitor {
  local: tokio::sync::Mutex<(Option<Snapshot>, Option<Sample>)>,
  fleet: tokio::sync::Mutex<Option<(Instant, Value)>>,
}

// Keep the expensive work out of the change feed. Multiple open pages share a
// baseline and a short cache, and a peer never forwards a sampling request.
pub(crate) async fn fleet(s: &Arc<Shared>) -> Value {
  let mut cache = s.apps.live.cpu.fleet.lock().await;
  if let Some((at, value)) = &*cache
    && at.elapsed() < Duration::from_secs(2)
  {
    return value.clone();
  }
  let peers = crate::node::known_peers(s).await;
  let asks = peers.into_iter().map(|p| async move {
    let request = crate::elsewhere::ask_peer(s, &p.name, &Question::Cpu);
    let sample = match tokio::time::timeout(Duration::from_secs(2), request).await {
      Ok(Ok(Reply::Lines(lines))) => lines
        .first()
        .and_then(|line| serde_json::from_str::<Sample>(line).ok()),
      _ => None,
    };
    (p.name, sample)
  });
  let (here, others) = tokio::join!(local(s), futures_util::future::join_all(asks));
  let mut nodes = vec![json!({"node":s.state().node.to_string(),"sample":here})];
  nodes.extend(
    others
      .into_iter()
      .map(|(node, sample)| json!({"node":node,"sample":sample})),
  );
  let result = json!({"nodes":nodes});
  *cache = Some((Instant::now(), result.clone()));
  result
}

pub(crate) async fn answer(s: &Arc<Shared>) -> Reply {
  Reply::Lines(vec![json!(local(s).await).to_string()])
}

async fn read() -> Option<Snapshot> {
  tokio::task::spawn_blocking(snapshot).await.ok().flatten()
}
async fn local(s: &Arc<Shared>) -> Option<Sample> {
  let mut state = s.apps.live.cpu.local.lock().await;
  if let Some(prev) = &state.0
    && prev.at.elapsed() < Duration::from_secs(2)
  {
    return state.1.clone();
  }
  let prev = match state.0.take() {
    Some(prev) if prev.at.elapsed() < Duration::from_secs(15) => prev,
    _ => {
      let first = read().await?;
      tokio::time::sleep(Duration::from_millis(650)).await;
      first
    }
  };
  let shells = s
    .shells
    .sessions
    .lock()
    .await
    .iter()
    .filter_map(|(key, session)| Some((session.shell_pid()?, key.split_once(':')?.0.to_owned())))
    .collect();
  let data = s.data.clone();
  let (now, disk) =
    tokio::task::spawn_blocking(move || (snapshot(), crate::transfer::disk_space(&data)))
      .await
      .ok()?;
  let now = now?;
  let working = s.detached.steers.lock().expect("steers lock").len();
  let mut sample = split(&prev, &now, std::process::id() as i32, &shells, working);
  if let Some(sample) = &mut sample {
    sample.disk = disk.filter(|d| d.total > 0 && d.available <= d.total);
  }
  *state = (Some(now), sample.clone());
  sample
}

struct Process {
  parent: i32,
  start: u64,
  cpu: u64,
}
struct Snapshot {
  at: Instant,
  cores: u32,
  total: u64,
  idle: u64,
  processes: HashMap<i32, Process>,
}

fn split(
  prev: &Snapshot,
  now: &Snapshot,
  root: i32,
  shells: &HashMap<i32, String>,
  working: usize,
) -> Option<Sample> {
  let total = now.total.checked_sub(prev.total)?;
  if total == 0 || prev.cores != now.cores {
    return None;
  }
  let idle = now.idle.checked_sub(prev.idle)?.min(total);
  let busy = 100. * (total - idle) as f64 / total as f64;
  // Linux process counters are in the same ticks as /proc/stat. Darwin
  // process times are converted from Mach ticks to ns at collection time.
  let capacity = if cfg!(target_os = "macos") {
    now.at.duration_since(prev.at).as_nanos() as f64 * now.cores as f64
  } else {
    total as f64
  };
  let delta = |pid: &i32, p: &Process| {
    prev
      .processes
      .get(pid)
      .filter(|old| old.start == p.start)
      .map_or(0, |old| p.cpu.saturating_sub(old.cpu))
  };
  let daemon = (100. * delta(&root, now.processes.get(&root)?) as f64 / capacity).min(busy);
  let mut children = 0.;
  let mut by_thread = HashMap::new();
  for (&pid, p) in &now.processes {
    let ticks = delta(&pid, p);
    if pid == root || ticks == 0 {
      continue;
    }
    let mut ancestor = pid;
    let mut thread = None;
    // A process may disappear or be reparented during enumeration.
    for _ in 0..now.processes.len() {
      if ancestor == root {
        let cpu = 100. * ticks as f64 / capacity;
        children += cpu;
        if let Some(t) = thread {
          *by_thread.entry(t).or_insert(0.) += cpu;
        }
        break;
      }
      thread = thread.or_else(|| shells.get(&ancestor));
      let Some(parent) = now.processes.get(&ancestor) else {
        break;
      };
      ancestor = parent.parent;
    }
  }
  let mut top: Vec<_> = by_thread
    .into_iter()
    .map(|(thread, cpu)| Hot {
      thread: thread.clone(),
      cpu,
    })
    .collect();
  top.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
  top.truncate(3);
  Some(Sample {
    cores: now.cores,
    busy,
    daemon,
    children: children.min(busy - daemon),
    working,
    top,
    disk: None,
  })
}

#[cfg(target_os = "linux")]
fn snapshot() -> Option<Snapshot> {
  use std::fs;
  let at = Instant::now();
  let stat = fs::read_to_string("/proc/stat").ok()?;
  // guest and guest_nice are already included in user and nice.
  let fields = stat
    .lines()
    .next()?
    .split_whitespace()
    .skip(1)
    .take(8)
    .map(str::parse::<u64>)
    .collect::<Result<Vec<_>, _>>()
    .ok()?;
  let idle = fields.get(3)? + fields.get(4)?;
  let cores = stat
    .lines()
    .skip(1)
    .take_while(|l| l.starts_with("cpu"))
    .count() as u32;
  let processes = fs::read_dir("/proc")
    .ok()?
    .flatten()
    .filter_map(|e| {
      let pid = e.file_name().to_str()?.parse().ok()?;
      let bytes = fs::read(e.path().join("stat")).ok()?;
      // comm can contain spaces, parentheses and non-UTF8 bytes.
      let rest = std::str::from_utf8(bytes.rsplit(|b| *b == b')').next()?).ok()?;
      let mut values = rest.split_whitespace();
      let parent = values.nth(1)?.parse().ok()?;
      let user = values.nth(9)?.parse::<u64>().ok()?;
      let system = values.next()?.parse::<u64>().ok()?;
      let start = values.nth(6)?.parse().ok()?;
      Some((
        pid,
        Process {
          parent,
          start,
          cpu: user + system,
        },
      ))
    })
    .collect();
  Some(Snapshot {
    at,
    cores,
    total: fields.iter().sum(),
    idle,
    processes,
  })
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, deprecated)]
fn snapshot() -> Option<Snapshot> {
  use std::mem::{size_of, size_of_val};
  static HOST: std::sync::OnceLock<libc::mach_port_t> = std::sync::OnceLock::new();
  let at = Instant::now();
  // proc_taskinfo uses Mach absolute ticks (not 1 ns on Apple Silicon).
  // SAFETY: mach_timebase_info writes the numerator and denominator here.
  let mut scale = libc::mach_timebase_info { numer: 0, denom: 0 };
  if unsafe { libc::mach_timebase_info(&mut scale) } != 0 || scale.denom == 0 {
    return None;
  }
  let mut ticks = [0i32; 4];
  let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
  // SAFETY: HOST_CPU_LOAD_INFO writes four integers. Retain one send right
  // for the process lifetime rather than acquiring one per sample.
  let rc = unsafe {
    libc::host_statistics(
      *HOST.get_or_init(|| libc::mach_host_self()),
      libc::HOST_CPU_LOAD_INFO,
      ticks.as_mut_ptr(),
      &mut count,
    )
  };
  if rc != 0 || count != 4 {
    return None;
  }
  let ticks = ticks.map(|v| u64::from(v as u32));
  // SAFETY: sysconf has no pointer arguments. proc_listallpids with a
  // null buffer estimates the entry count, then takes a size in bytes.
  let cores = u32::try_from(unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }).ok()?;
  let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
  if n <= 0 || cores == 0 {
    return None;
  }
  let mut pids = vec![0i32; n as usize + 64];
  let n = unsafe {
    libc::proc_listallpids(
      pids.as_mut_ptr().cast(),
      size_of_val(pids.as_slice()).try_into().ok()?,
    )
  };
  let processes = pids
    .into_iter()
    .take(n.try_into().ok()?)
    .filter_map(|pid| {
      let mut info = std::mem::MaybeUninit::<libc::proc_taskallinfo>::zeroed();
      let bytes = size_of::<libc::proc_taskallinfo>() as i32;
      // SAFETY: only read a complete proc_taskallinfo of the requested size.
      if unsafe {
        libc::proc_pidinfo(
          pid,
          libc::PROC_PIDTASKALLINFO,
          0,
          info.as_mut_ptr().cast(),
          bytes,
        )
      } != bytes
      {
        return None;
      }
      let info = unsafe { info.assume_init() };
      Some((
        pid,
        Process {
          parent: info.pbsd.pbi_ppid as i32,
          start: info.pbsd.pbi_start_tvsec * 1_000_000 + info.pbsd.pbi_start_tvusec,
          cpu: ((u128::from(info.ptinfo.pti_total_user)
            + u128::from(info.ptinfo.pti_total_system))
            * u128::from(scale.numer)
            / u128::from(scale.denom))
          .try_into()
          .ok()?,
        },
      ))
    })
    .collect();
  Some(Snapshot {
    at,
    cores,
    total: ticks.iter().sum(),
    idle: ticks[2],
    processes,
  })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn snapshot() -> Option<Snapshot> {
  None
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  #[cfg(unix)]
  fn disk_is_optional_and_reports_the_data_volume() {
    let old = json!({"cores":1,"busy":0,"daemon":0,"children":0,"working":0,"top":[]});
    let mut sample: Sample = serde_json::from_value(old).unwrap();
    assert!(sample.disk.is_none());
    sample.disk = crate::transfer::disk_space(&std::env::temp_dir());
    let wire = json!(sample);
    let disk = serde_json::from_value::<Sample>(wire)
      .unwrap()
      .disk
      .unwrap();
    assert!(disk.total > 0 && disk.available <= disk.total);
  }

  #[cfg(target_os = "macos")]
  #[test]
  #[allow(unsafe_code)]
  fn process_counters_match_the_process_clock() {
    let clock = || {
      let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
      };
      // SAFETY: the OS writes a timespec to the supplied buffer.
      assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) },
        0
      );
      ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
    };
    let sampled = || snapshot().unwrap().processes[&(std::process::id() as i32)].cpu;
    // Bracket both scans so concurrent tests and slow enumeration are OK.
    let outer = clock();
    let first = sampled();
    let inner = clock();
    while clock() - inner < 50_000_000 {
      std::hint::spin_loop();
    }
    let lower = clock() - inner;
    let delta = sampled() - first;
    let upper = clock() - outer;
    assert!(
      (lower / 2..=upper * 2).contains(&delta),
      "{lower}..{upper} ns, got {delta}"
    );
  }

  #[test]
  fn split_and_group_grandchildren_without_counting_external_work() {
    let at = Instant::now();
    let snap = |n| Snapshot {
      cores: 4,
      total: 1000 * n,
      idle: 200 * n,
      at: at + Duration::from_nanos(250 * n),
      processes: HashMap::from([
        (
          1,
          Process {
            parent: 0,
            start: 1,
            cpu: 100 * n,
          },
        ),
        (
          2,
          Process {
            parent: 1,
            start: 1,
            cpu: 50 * n,
          },
        ),
        (
          3,
          Process {
            parent: 2,
            start: 1,
            cpu: 350 * n,
          },
        ),
        (
          4,
          Process {
            parent: 0,
            start: 1,
            cpu: 300 * n,
          },
        ),
        (
          5,
          Process {
            parent: 1,
            start: n,
            cpu: 500 * n,
          },
        ),
      ]),
    };
    let x = split(&snap(1), &snap(2), 1, &HashMap::from([(2, "a".into())]), 2).unwrap();
    assert_eq!((x.busy, x.daemon, x.children), (80., 10., 40.));
    assert_eq!(x.top[0].thread, "a");
    assert_eq!(x.top[0].cpu, 40.);
  }
}
