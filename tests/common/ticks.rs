use freemkv_engine::progress::PassProgress;
use std::sync::Mutex;

/// Every progress tick a pass reports, in order.
#[derive(Default)]
pub struct Ticks(pub Mutex<Vec<PassProgress>>);

impl freemkv_engine::Events for Ticks {
    fn event(&self, e: &freemkv_engine::event::Event<'_>) {
        if let freemkv_engine::event::Event::Pass(p) = e {
            self.0.lock().unwrap().push((*p).clone());
        }
    }
}
