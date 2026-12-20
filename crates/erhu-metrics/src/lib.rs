mod cache;
mod tui;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod nvidia;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use cache::{status_detail, status_summary};
pub use tui::{show, start_sampler};

#[derive(Default, Serialize, Deserialize)]
struct Snapshot {
    cpu: Option<u8>,
    cores: Vec<(u32, Option<u8>)>,
    memory: Option<Memory>,
    gpus: Vec<Gpu>,
    unified_memory: bool,
}

#[derive(Serialize, Deserialize)]
struct Memory {
    used: u64,
    total: u64,
}

#[derive(Serialize, Deserialize)]
struct Gpu {
    name: String,
    utilization: Option<u8>,
    memory: Option<Memory>,
    unified_memory: bool,
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1_u64 << 30) as f64
}

impl Snapshot {
    fn summary(&self) -> String {
        let mut items = Vec::with_capacity(3);
        if let Some(cpu) = self.cpu {
            items.push(format!("CPU {cpu}%"));
        }
        if let Some(memory) = &self.memory {
            items.push(format!(
                "RAM {:.0}/{:.0}G",
                gib(memory.used),
                gib(memory.total)
            ));
        }
        if let Some(gpu) = self.gpus.iter().filter_map(|gpu| gpu.utilization).max() {
            items.push(format!("GPU {gpu}%"));
        }
        items.join(" · ")
    }
}

#[derive(Clone, Copy)]
struct CpuTicks {
    busy: u64,
    idle: u64,
    wait: u64,
}

#[derive(Default)]
struct CpuSampler {
    previous: BTreeMap<u32, CpuTicks>,
}

impl CpuSampler {
    fn update(&mut self, current: BTreeMap<u32, CpuTicks>, snapshot: &mut Snapshot) {
        let mut busy_total = 0;
        let mut total = 0;
        snapshot.cores = current
            .iter()
            .map(|(&id, &ticks)| {
                let utilization = self.previous.get(&id).and_then(|old| {
                    let busy = ticks.busy.checked_sub(old.busy)?;
                    let idle = ticks.idle.checked_sub(old.idle)?;
                    // Linux may decrease iowait when its accounting changes.
                    let elapsed = busy + idle + ticks.wait.saturating_sub(old.wait);
                    busy_total += busy;
                    total += elapsed;
                    percent(busy, elapsed)
                });
                (id, utilization)
            })
            .collect();
        snapshot.cpu = percent(busy_total, total);
        self.previous = current;
    }
}

fn percent(value: u64, total: u64) -> Option<u8> {
    (total != 0).then(|| (value as f64 / total as f64 * 100.0).round().min(100.0) as u8)
}

fn sample_cpu(snapshot: &mut Snapshot, cpu: &mut CpuSampler) {
    #[cfg(target_os = "linux")]
    {
        cpu.update(linux::cpu_ticks().unwrap_or_default(), snapshot);
        snapshot.memory = linux::memory();
    }
    #[cfg(target_os = "macos")]
    macos::sample(snapshot, cpu);
}
