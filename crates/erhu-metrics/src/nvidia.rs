use std::ffi::{CStr, c_char, c_uint, c_void};
use std::sync::mpsc::{Receiver, sync_channel};
use std::thread;
use std::time::Duration;

use libloading::{Library, Symbol};

use crate::{Gpu, Memory};

type Device = *mut c_void;
type Status = c_uint;

#[repr(C)]
#[derive(Default)]
struct Utilization {
    gpu: c_uint,
    memory: c_uint,
}

#[repr(C)]
#[derive(Default)]
struct DeviceMemory {
    total: u64,
    free: u64,
    used: u64,
}

pub fn start(interval: Duration) -> std::io::Result<Receiver<Vec<Gpu>>> {
    let (send, receive) = sync_channel(1);
    thread::Builder::new()
        .name("erhu-nvml".into())
        .spawn(move || {
            // SAFETY: this is the NVIDIA driver library, with symbols matching the NVML ABI below.
            if let Ok(library) = unsafe { Library::new("libnvidia-ml.so.1") } {
                // SAFETY: all NVML calls and handles stay in this thread while the library is loaded.
                unsafe { poll(&library, interval, send) };
            }
        })?;
    Ok(receive)
}

unsafe fn poll(library: &Library, interval: Duration, send: std::sync::mpsc::SyncSender<Vec<Gpu>>) {
    // SAFETY: the exported NVML C function signatures are declared on each lookup.
    unsafe {
        let Ok(init): Result<Symbol<unsafe extern "C" fn() -> Status>, _> =
            library.get(b"nvmlInit_v2")
        else {
            return;
        };
        let Ok(count): Result<Symbol<unsafe extern "C" fn(*mut c_uint) -> Status>, _> =
            library.get(b"nvmlDeviceGetCount_v2")
        else {
            return;
        };
        let Ok(handle): Result<Symbol<unsafe extern "C" fn(c_uint, *mut Device) -> Status>, _> =
            library.get(b"nvmlDeviceGetHandleByIndex_v2")
        else {
            return;
        };
        let Ok(name): Result<
            Symbol<unsafe extern "C" fn(Device, *mut c_char, c_uint) -> Status>,
            _,
        > = library.get(b"nvmlDeviceGetName") else {
            return;
        };
        let Ok(utilization): Result<
            Symbol<unsafe extern "C" fn(Device, *mut Utilization) -> Status>,
            _,
        > = library.get(b"nvmlDeviceGetUtilizationRates") else {
            return;
        };
        let Ok(memory_info): Result<
            Symbol<unsafe extern "C" fn(Device, *mut DeviceMemory) -> Status>,
            _,
        > = library.get(b"nvmlDeviceGetMemoryInfo") else {
            return;
        };
        let Ok(shutdown): Result<Symbol<unsafe extern "C" fn() -> Status>, _> =
            library.get(b"nvmlShutdown")
        else {
            return;
        };

        if init() != 0 {
            return;
        }
        loop {
            let mut devices = 0;
            let mut gpus = Vec::new();
            if count(&mut devices) == 0 {
                for index in 0..devices {
                    let mut device = std::ptr::null_mut();
                    if handle(index, &mut device) != 0 {
                        continue;
                    }
                    let mut name_buf = [0u8; 128];
                    let named = name(
                        device,
                        name_buf.as_mut_ptr().cast(),
                        name_buf.len() as c_uint,
                    ) == 0;
                    let label = match CStr::from_bytes_until_nul(&name_buf) {
                        Ok(label) if named && !label.is_empty() => {
                            label.to_string_lossy().into_owned()
                        }
                        _ => format!("NVIDIA GPU {index}"),
                    };
                    let mut rates = Utilization::default();
                    let utilization = (utilization(device, &mut rates) == 0 && rates.gpu <= 100)
                        .then_some(rates.gpu as u8);
                    let mut mem = DeviceMemory::default();
                    let memory =
                        (memory_info(device, &mut mem) == 0 && mem.total > 0).then_some(Memory {
                            used: mem.used,
                            total: mem.total,
                        });
                    // GB10 has unified memory, and NVML does not report a dedicated framebuffer.
                    let unified_memory = memory.is_none()
                        && label.split_ascii_whitespace().any(|word| word == "GB10");
                    gpus.push(Gpu {
                        name: label,
                        utilization,
                        memory,
                        unified_memory,
                    });
                }
            }
            if send.send(gpus).is_err() {
                break;
            }
            thread::sleep(interval);
        }
        shutdown();
    }
}
