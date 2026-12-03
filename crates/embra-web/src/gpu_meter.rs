//! The GPU meter of the status strip (`/api/status`, `system.gpus`): how
//! busy each GPU of the machine is, and its memory.
//!
//! A sampler runs every [`INTERVAL`] on the blocking pool and keeps its last
//! readings; the status handler hands out the copy it holds. The reader is
//! `embra_boot::gpu_meter`, which the brain's `system_status` reads through
//! as well: which GPUs have one (amdgpu, i915, xe, nvidia) and how each is
//! read is said there. A GPU with no reader (virtio-gpu, QEMU's standard
//! VGA, the firmware's framebuffer) is left out, so a virtual machine shows
//! no GPU meter.

use embra_boot::gpu_meter::{Reading, Sampler};
use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often the GPUs are read.
pub const INTERVAL: Duration = Duration::from_secs(5);

/// One GPU's reading, as `/api/status` sends it (guard
/// `the_gpu_readings_json_shape_is_pinned`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GpuReading {
    /// The PCI address: `0000:c5:00.0`.
    pub id: String,
    /// The kernel driver: `amdgpu`, `i915`, `xe`, `nvidia`.
    pub driver: String,
    /// What the driver calls the GPU, where it says (amdgpu's
    /// `product_name`, nvidia-smi's `name`).
    pub name: Option<String>,
    /// How busy it is, 0 to 100; `None` until two samples exist, and for a
    /// GPU that is asleep.
    pub busy_pct: Option<f64>,
    /// Its runtime power state is `suspended`: it was not read.
    pub asleep: bool,
    pub vram_used_bytes: Option<u64>,
    pub vram_total_bytes: Option<u64>,
    pub gtt_used_bytes: Option<u64>,
    pub gtt_total_bytes: Option<u64>,
}

impl From<Reading> for GpuReading {
    fn from(r: Reading) -> Self {
        GpuReading {
            id: r.id,
            driver: r.driver,
            name: r.name,
            busy_pct: r.busy_pct,
            asleep: r.asleep,
            vram_used_bytes: r.vram_used_bytes,
            vram_total_bytes: r.vram_total_bytes,
            gtt_used_bytes: r.gtt_used_bytes,
            gtt_total_bytes: r.gtt_total_bytes,
        }
    }
}

/// The sampler's last readings, shared with the status handler.
#[derive(Clone, Default)]
pub struct GpuMeter {
    readings: Arc<Mutex<Vec<GpuReading>>>,
}

impl GpuMeter {
    /// The sampler, on the blocking pool every [`INTERVAL`], over this
    /// machine's `/sys` and `/proc`.
    pub fn spawn() -> Self {
        let meter = GpuMeter::default();
        let shared = meter.readings.clone();
        tokio::spawn(async move {
            let sampler = Arc::new(Mutex::new(Sampler::of_this_machine()));
            let mut tick = tokio::time::interval(INTERVAL);
            loop {
                tick.tick().await;
                let sampler = sampler.clone();
                let readings: Vec<GpuReading> = tokio::task::spawn_blocking(move || sampler.lock().map(|mut s| s.sample(Instant::now())).unwrap_or_default())
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .map(GpuReading::from)
                    .collect();
                if let Ok(mut held) = shared.lock() {
                    *held = readings;
                }
            }
        });
        meter
    }

    /// The last readings: one a GPU with a reader, none on a machine with
    /// none.
    pub fn readings(&self) -> Vec<GpuReading> {
        self.readings.lock().map(|r| r.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `/api/status` sends for a GPU: the page's `GpuMetric` reads these
    /// names.
    #[test]
    fn the_gpu_readings_json_shape_is_pinned() {
        let reading = GpuReading {
            id: "0000:c5:00.0".into(),
            driver: "amdgpu".into(),
            name: Some("AMD Radeon 8060S".into()),
            busy_pct: Some(12.0),
            asleep: false,
            vram_used_bytes: Some(1),
            vram_total_bytes: Some(2),
            gtt_used_bytes: Some(3),
            gtt_total_bytes: Some(4),
        };
        assert_eq!(
            serde_json::to_string(&reading).unwrap(),
            r#"{"id":"0000:c5:00.0","driver":"amdgpu","name":"AMD Radeon 8060S","busy_pct":12.0,"asleep":false,"vram_used_bytes":1,"vram_total_bytes":2,"gtt_used_bytes":3,"gtt_total_bytes":4}"#
        );
    }

    /// The reader's reading goes to the page whole: no figure is dropped on
    /// the way into the shape `/api/status` sends.
    #[test]
    fn a_reading_reaches_the_page_with_every_figure() {
        let read = Reading {
            id: "0000:08:00.0".into(),
            driver: "nvidia".into(),
            name: Some("NVIDIA GeForce RTX 3080 Ti".into()),
            busy_pct: Some(41.0),
            asleep: false,
            vram_used_bytes: Some(5),
            vram_total_bytes: Some(6),
            gtt_used_bytes: Some(7),
            gtt_total_bytes: Some(8),
        };
        assert_eq!(
            serde_json::to_string(&GpuReading::from(read)).unwrap(),
            r#"{"id":"0000:08:00.0","driver":"nvidia","name":"NVIDIA GeForce RTX 3080 Ti","busy_pct":41.0,"asleep":false,"vram_used_bytes":5,"vram_total_bytes":6,"gtt_used_bytes":7,"gtt_total_bytes":8}"#
        );
    }
}
