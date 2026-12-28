//! The log lines a test reads back.

use std::future::Future;
use std::sync::{Mutex, Once};

/// The targets whose lines are kept.
const KEPT: &str = "kg::sweep=info,anthropic::usage=info,gemini::usage=info,openai::usage=info,openai_compat::usage=info,provider::openai_compat::streaming=warn";

#[derive(Clone)]
struct Sink(&'static Mutex<Vec<u8>>);

impl std::io::Write for Sink {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
    type Writer = Sink;
    fn make_writer(&'a self) -> Sink {
        self.clone()
    }
}

/// The kept lines of the test process, written by one global subscriber
/// installed on first use. A subscriber scoped to one test is not enough:
/// tracing computes a callsite's interest on the thread that first hits it,
/// and in a parallel suite that is often another test's thread with no
/// subscriber, after which the callsite stays off for the scoped one. Each
/// line carries its thread id, so a test reads back its own.
fn kept() -> &'static Mutex<Vec<u8>> {
    static SINK: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(KEPT))
            .with_writer(Sink(&SINK))
            .with_ansi(false)
            .with_thread_ids(true)
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("the test process has no other global subscriber");
    });
    &SINK
}

/// Runs `f` and returns what it gives, with the lines of [`KEPT`]'s targets
/// this thread logged while it ran. A `#[tokio::test]` runs the tasks it
/// spawns on its own thread, so their lines are among them.
pub(crate) async fn logged<F: Future>(f: F) -> (F::Output, Vec<String>) {
    let kept = kept();
    let start = kept.lock().unwrap().len();
    let out = f.await;
    let bytes = kept.lock().unwrap()[start..].to_vec();
    // As the subscriber writes it: `ThreadId(02)`.
    let me = format!("{:0>2?}", std::thread::current().id());
    let lines = String::from_utf8(bytes)
        .unwrap()
        .lines()
        .filter(|l| l.contains(&me))
        .map(str::to_string)
        .collect();
    (out, lines)
}
