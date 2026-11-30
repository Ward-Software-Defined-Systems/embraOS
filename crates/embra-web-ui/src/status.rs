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
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct StatusData {
    #[serde(default)]
    pub services: Vec<Svc>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub system: Option<SystemMetrics>,
    /// The machine's theme. A web console from before the themes names none.
    #[serde(default)]
    pub theme: Option<String>,
    /// The machine's font and the size of its text. A web console from
    /// before the fonts names neither.
    #[serde(default)]
    pub font: Option<String>,
    #[serde(default)]
    pub font_size: Option<u16>,
}

/// Create the status signal and start the 5 s poll loop.
pub fn use_status() -> RwSignal<StatusData> {
    let sig = RwSignal::new(StatusData::default());
    spawn_local(async move {
        loop {
            if let Ok(resp) = gloo_net::http::Request::get("/api/status").send().await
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
