use libfreemkv::progress::PassProgress;
use std::sync::Mutex;

/// Every progress tick a pass reports, in order.
#[derive(Default)]
pub struct Ticks(pub Mutex<Vec<PassProgress>>);

impl libfreemkv::Events for Ticks {
    fn event(&self, e: &libfreemkv::Event<'_>) {
        if let libfreemkv::Event::Pass(p) = e {
            self.0.lock().unwrap().push((*p).clone());
        }
    }
}
