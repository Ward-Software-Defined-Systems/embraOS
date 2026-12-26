//! Polls `GET /api/status` every 5 s into a reactive signal.

use leptos::prelude::*;
use serde::Deserialize;
use wasm_bindgen_futures::spawn_local;

/// One pill of the status strip, as the server sends it. The strip renders
/// the rows that arrive, whatever their names: a new pill is a new row on
/// the server and no change here.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Svc {
    pub name: String,
    pub state: String,
    #[serde(default)]
    pub detail: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct SystemMetrics {
    /// `None` on the first poll (no baseline) or non-Linux dev build.
    #[serde(default)]
    pub cpu_pct: Option<f64>,
    #[serde(default)]
    pub mem_total_bytes: Option<u64>,
    #[serde(default)]
    pub mem_used_bytes: Option<u64>,
    #[serde(default)]
    pub mem_pct: Option<f64>,
    #[serde(default)]
    pub load1: Option<f64>,
    #[serde(default)]
    pub load5: Option<f64>,
    #[serde(default)]
    pub load15: Option<f64>,
    /// Logical core count, for grading load average relative to capacity.
    #[serde(default)]
    pub cpu_count: Option<u32>,
    /// DATA (`/embra/data`) partition usage — drives its own pill.
    #[serde(default)]
    pub data_pct: Option<f64>,
    #[serde(default)]
    pub data_total_bytes: Option<u64>,
    #[serde(default)]
    pub data_used_bytes: Option<u64>,
    /// STATE (`/embra/state`) partition usage — drives its own pill.
    #[serde(default)]
    pub state_pct: Option<f64>,
    #[serde(default)]
    pub state_total_bytes: Option<u64>,
    #[serde(default)]
    pub state_used_bytes: Option<u64>,
    /// One a GPU the machine's meter reads (embra-web's `gpu_meter.rs`):
    /// none on a machine without one, a virtual machine's among them.
    #[serde(default)]
    pub gpus: Vec<GpuMetric>,
}

/// One GPU's reading, as `/api/status` sends it in `system.gpus` (embra-web
/// pins the names: `the_gpu_readings_json_shape_is_pinned`).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct GpuMetric {
    /// The PCI address: `0000:c5:00.0`.
    #[serde(default)]
    pub id: String,
    /// The kernel driver: `amdgpu`, `i915`, `xe`, `nvidia`.
    #[serde(default)]
    pub driver: String,
    #[serde(default)]
    pub name: Option<String>,
    /// How busy it is, 0 to 100; none until the meter has two samples, and
    /// none for a GPU that is asleep.
    #[serde(default)]
    pub busy_pct: Option<f64>,
    /// Its runtime power state is suspended: it was not read.
    #[serde(default)]
    pub asleep: bool,
    #[serde(default)]
    pub vram_used_bytes: Option<u64>,
    #[serde(default)]
    pub vram_total_bytes: Option<u64>,
    #[serde(default)]
    pub gtt_used_bytes: Option<u64>,
    #[serde(default)]
    pub gtt_total_bytes: Option<u64>,
}

/// How full the open session's context window is, as `/api/status` names
/// it (`context`): the tokens of the session's last request as the model
/// server counted them, the model's context window where one is reported,
/// and the sentence for the meter's tooltip.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct ContextMeter {
    #[serde(default)]
    pub tokens: u64,
    #[serde(default)]
    pub window: Option<u64>,
    #[serde(default)]
    pub detail: String,
}

impl ContextMeter {
    /// The request as a share of the window in whole hundredths, 0 to 100
    /// and more, rounded down as the brain says it in the tooltip and as
    /// `/swarm roll auto` reads it; none without a window.
    pub fn pct(&self) -> Option<f64> {
        let window = self.window.filter(|window| *window > 0)?;
        Some((self.tokens.saturating_mul(100) / window) as f64)
    }

    /// The tokens in a few characters, for a meter without a window:
    /// `812`, `41k`, `1.2M`.
    pub fn short(&self) -> String {
        match self.tokens {
            tokens if tokens >= 1_000_000 => format!("{:.1}M", tokens as f64 / 1_000_000.0),
            tokens if tokens >= 1_000 => format!("{}k", tokens / 1_000),
            tokens => tokens.to_string(),
        }
    }
}

/// One of the web console's two doors, as `/api/status` names it: its
/// port, and for the swarm page's whether it is open.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Door {
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub open: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct StatusData {
    #[serde(default)]
    pub services: Vec<Svc>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub system: Option<SystemMetrics>,
    /// The open session's context, for the strip's `CTX` meter. None until
    /// the model has read a request of the session, and from a web console
    /// that says nothing of it.
    #[serde(default)]
    pub context: Option<ContextMeter>,
    /// The machine's theme. A web console from before the themes names none.
    #[serde(default)]
    pub theme: Option<String>,
    /// The machine's font and the size of its text. A web console from
    /// before the fonts names neither.
    #[serde(default)]
    pub font: Option<String>,
    #[serde(default)]
    pub font_size: Option<u16>,
    /// The console's door and the swarm page's (embraOS-Epoch-Swarm,
    /// experimental): each page links to the other by its port. A web
    /// console from before the swarm page names neither.
    #[serde(default)]
    pub console_page: Option<Door>,
    #[serde(default)]
    pub swarm_page: Option<Door>,
    /// Where the swarm stands on this instance, for a page that has no
    /// swarm feed of its own. None while the swarm service does not
    /// answer, and from a web console that says nothing of it.
    #[serde(default)]
    pub swarm: Option<embra_tools_core::swarm_page::Standing>,
}

/// Create the status signal and start the 5 s poll loop.
pub fn use_status() -> RwSignal<StatusData> {
    let sig = RwSignal::new(StatusData::default());
    spawn_local(async move {
        loop {
            let answer = gloo_net::http::Request::get("/api/status").send().await;
            // The console login ended this browser's session: the page
            // shows the login.
            if answer.as_ref().is_ok_and(|resp| resp.status() == 423) {
                crate::login::reload();
                return;
            }
            if let Ok(resp) = answer
                && let Ok(data) = resp.json::<StatusData>().await
            {
                if let Some(theme) = data.theme.as_deref() {
                    crate::theme::follow(theme);
                }
                if let (Some(font), Some(size)) = (data.font.as_deref(), data.font_size) {
                    crate::font::follow(font, size);
                }
                sig.set(data);
            }
            gloo_timers::future::TimeoutFuture::new(5_000).await;
        }
    });
    sig
}
