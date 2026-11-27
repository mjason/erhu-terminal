use std::collections::BTreeMap;
use std::fs;

use crate::{CpuTicks, Memory};

pub fn cpu_ticks() -> std::io::Result<BTreeMap<u32, CpuTicks>> {
    Ok(parse_cpu_ticks(&fs::read_to_string("/proc/stat")?))
}

fn parse_cpu_ticks(text: &str) -> BTreeMap<u32, CpuTicks> {
    text.lines()
        .take_while(|line| line.starts_with("cpu"))
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let id = fields.next()?.strip_prefix("cpu")?.parse().ok()?;
            let mut ticks = [0; 8];
            for (index, field) in fields.take(ticks.len()).enumerate() {
                ticks[index] = field.parse::<u64>().ok()?;
            }
            // guest and guest_nice are already included in user and nice.
            let [user, nice, system, idle, wait, irq, softirq, steal] = ticks;
            Some((
                id,
                CpuTicks {
                    busy: user + nice + system + irq + softirq + steal,
                    idle,
                    wait,
                },
            ))
        })
        .collect()
}

pub fn memory() -> Option<Memory> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    let read = |key| {
        meminfo
            .lines()
            .find_map(|line| line.strip_prefix(key))?
            .split_ascii_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    };
    let total = read("MemTotal:")?;
    let available = read("MemAvailable:")?;
    Some(Memory {
        used: total.saturating_sub(available),
        total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CpuSampler, Snapshot};

    #[test]
    fn per_core_load_is_weighted_and_hotplugged_cores_need_a_baseline() {
        let before = "cpu 0\ncpu0 10 0 0 10 3 0 0 0\ncpu1 10 0 0 10 0 0 0 0\nintr 5";
        let after =
            "cpu 0\ncpu0 20 0 0 10 2 0 0 0 10 0\ncpu1 10 0 0 30 0 0 0 0\ncpu3 8 0 0 4 0 0 0 0";
        let mut sampler = CpuSampler::default();
        let mut snapshot = Snapshot::default();
        sampler.update(parse_cpu_ticks(before), &mut snapshot);
        assert_eq!(snapshot.cpu, None);
        sampler.update(parse_cpu_ticks(after), &mut snapshot);
        assert_eq!(
            snapshot.cores,
            vec![(0, Some(100)), (1, Some(0)), (3, None)]
        );
        assert_eq!(snapshot.cpu, Some(33));
    }
}
