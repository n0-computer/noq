//! Runtime selection and pinned current-thread runtime for `noq-perf`.

use std::{
    collections::HashMap,
    future::Future,
    io,
    net::UdpSocket,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use anyhow::Result;
use clap::ValueEnum;
use noq::{AsyncTimer, AsyncUdpSocket, Runtime, TaskKind, TokioRuntime};
use tokio::runtime::Handle;

/// Selects how tokio and noq tasks are scheduled.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum RuntimeMode {
    /// Single-threaded current-thread tokio runtime for everything.
    St,
    /// Multi-threaded tokio runtime for everything.
    Mt,
    /// Multi-threaded runtime for the app, pinned current-thread runtimes for noq tasks.
    Pinned,
}

/// Builds the tokio application runtime and the `noq::Runtime` for `mode`.
pub fn build_runtimes(
    mode: RuntimeMode,
    cores: &[usize],
) -> Result<(tokio::runtime::Runtime, Arc<dyn Runtime>)> {
    let app_rt = match mode {
        RuntimeMode::St => tokio::runtime::Builder::new_current_thread(),
        RuntimeMode::Mt | RuntimeMode::Pinned => tokio::runtime::Builder::new_multi_thread(),
    }
    .enable_all()
    .build()?;

    let noq_rt: Arc<dyn Runtime> = match mode {
        RuntimeMode::St | RuntimeMode::Mt => Arc::new(TokioRuntime),
        RuntimeMode::Pinned => {
            let cores = if cores.is_empty() { &[0][..] } else { cores };
            Arc::new(PinnedRuntime::new(cores)?)
        }
    };

    Ok((app_rt, noq_rt))
}

/// Runs noq's tasks on current-thread runtimes, one per core, each pinned to its core on Linux.
///
/// Places global tasks on the first thread and spreads per-connection tasks round-robin across the
/// remaining threads, keeping tasks for the same connection on the same thread.
#[derive(Debug)]
struct PinnedRuntime {
    handles: Vec<Handle>,
    conn_cores: Mutex<HashMap<usize, usize>>,
    next: AtomicUsize,
}

impl PinnedRuntime {
    fn new(cores: &[usize]) -> io::Result<Self> {
        let mut handles = Vec::with_capacity(cores.len());
        for &core in cores {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name(format!("noq-core-{core}"))
                .spawn(move || {
                    let pinned = pin_to_core(core);
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map(|rt| (rt, pinned));
                    match rt {
                        Ok((rt, pinned)) => {
                            let _ = tx.send(pinned.map(|()| rt.handle().clone()));
                            rt.block_on(std::future::pending::<()>());
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e));
                        }
                    }
                })?;
            handles.push(rx.recv().map_err(io::Error::other)??);
        }
        Ok(Self {
            handles,
            conn_cores: Mutex::new(HashMap::new()),
            next: AtomicUsize::new(0),
        })
    }
}

impl Runtime for PinnedRuntime {
    fn new_timer(&self, t: Instant) -> Pin<Box<dyn AsyncTimer>> {
        let handle = Handle::try_current().unwrap_or_else(|_| self.handles[0].clone());
        let _guard = handle.enter();
        TokioRuntime.new_timer(t)
    }

    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        self.handles[0].spawn(future);
    }

    fn spawn_task(&self, kind: TaskKind, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        let n = self.handles.len();
        let i = match kind {
            TaskKind::Connection { stable_id, .. } if n > 1 => {
                let mut map = self.conn_cores.lock().unwrap();
                *map.entry(stable_id)
                    .or_insert_with(|| 1 + self.next.fetch_add(1, Ordering::Relaxed) % (n - 1))
            }
            TaskKind::Global { .. } | _ => 0,
        };
        self.handles[i].spawn(future);
    }

    fn wrap_udp_socket(&self, sock: UdpSocket) -> io::Result<Box<dyn AsyncUdpSocket>> {
        let _guard = self.handles[0].enter();
        TokioRuntime.wrap_udp_socket(sock)
    }
}

#[cfg(target_os = "linux")]
fn pin_to_core(core: usize) -> io::Result<()> {
    // SAFETY: `set` is a zeroed `cpu_set_t`, which `CPU_SET` and `sched_setaffinity` accept.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(core, &mut set);
        if libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn pin_to_core(_core: usize) -> io::Result<()> {
    Ok(())
}
