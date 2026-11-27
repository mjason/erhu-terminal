#![allow(deprecated)] // Mach calls exposed by libc.

use std::collections::BTreeMap;
use std::{io, mem, ptr, slice};

use crate::{CpuSampler, CpuTicks, Memory, Snapshot};

unsafe extern "C" {
    fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;
}

struct Host(libc::mach_port_t);

impl Drop for Host {
    fn drop(&mut self) {
        // SAFETY: mach_host_self returned one send right for this task.
        unsafe { mach_port_deallocate(libc::mach_task_self(), self.0) };
    }
}

pub fn sample(snapshot: &mut Snapshot, cpu: &mut CpuSampler) {
    // SAFETY: mach_host_self takes no arguments and returns a send right.
    let host = Host(unsafe { libc::mach_host_self() });
    cpu.update(cpu_ticks(&host).unwrap_or_default(), snapshot);
    snapshot.memory = memory(&host);
    snapshot.unified_memory = cfg!(target_arch = "aarch64");
}

fn cpu_ticks(host: &Host) -> Result<BTreeMap<u32, CpuTicks>, libc::kern_return_t> {
    let mut cpu_count = 0;
    let mut count = 0;
    let mut info = ptr::null_mut();
    // SAFETY: Mach writes the counts and returns an allocated array on success.
    let status = unsafe {
        libc::host_processor_info(
            host.0,
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut cpu_count,
            &mut info,
            &mut count,
        )
    };
    if status != libc::KERN_SUCCESS {
        return Err(status);
    }
    if info.is_null() {
        return Ok(BTreeMap::new());
    }
    let len = count as usize;
    // SAFETY: the kernel allocated and initialized count integers at info.
    let ticks = unsafe { slice::from_raw_parts(info, len) }
        .chunks_exact(libc::CPU_STATE_MAX as usize)
        .take(cpu_count as usize)
        .enumerate()
        .map(|(id, states)| {
            let ticks = |state: libc::c_int| u64::from(states[state as usize] as u32);
            (
                id as u32,
                CpuTicks {
                    busy: ticks(libc::CPU_STATE_USER)
                        + ticks(libc::CPU_STATE_SYSTEM)
                        + ticks(libc::CPU_STATE_NICE),
                    idle: ticks(libc::CPU_STATE_IDLE),
                    wait: 0,
                },
            )
        })
        .collect();
    // SAFETY: release the Mach allocation after all slices into it are gone.
    unsafe {
        libc::vm_deallocate(
            libc::mach_task_self(),
            info as _,
            (len * mem::size_of::<libc::integer_t>()) as _,
        )
    };
    Ok(ticks)
}

fn memory(host: &Host) -> Option<Memory> {
    let mut stats = mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: the supplied buffer and count are for HOST_VM_INFO64.
    let status = unsafe {
        libc::host_statistics64(
            host.0,
            libc::HOST_VM_INFO64,
            stats.as_mut_ptr().cast(),
            &mut count,
        )
    };
    if status != libc::KERN_SUCCESS {
        return None;
    }
    // SAFETY: the buffer was zero-initialized and Mach supplied the available fields.
    let stats = unsafe { stats.assume_init() };
    let app = stats
        .internal_page_count
        .saturating_sub(stats.purgeable_count);
    let pages =
        u64::from(app) + u64::from(stats.wire_count) + u64::from(stats.compressor_page_count);
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let total = total_memory().ok()?;
    Some(Memory {
        used: pages
            .checked_mul(u64::try_from(page_size).ok()?)?
            .min(total),
        total,
    })
}

fn total_memory() -> io::Result<u64> {
    let mut bytes = 0u64;
    let mut len = mem::size_of_val(&bytes);
    // SAFETY: sysctlbyname writes at most len bytes to the supplied u64.
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut bytes as *mut u64).cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(bytes)
}
