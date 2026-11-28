use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use loophole_wire::FromAgent;
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
use objc2_foundation::NSString;

// macOS has no pasteboard change notification, so the change count is polled.
const POLL: Duration = Duration::from_millis(200);

#[derive(Default)]
struct State {
    next_id: u64,
    watchers: Vec<(u64, Sender<FromAgent>)>,
    /// The change count after the last copy, from either side.
    seen: isize,
}

#[derive(Clone)]
pub struct Pasteboard(Arc<Mutex<State>>);

pub struct Watch {
    id: u64,
    state: Arc<Mutex<State>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.watchers.retain(|(id, _)| *id != self.id);
    }
}

impl Pasteboard {
    #[expect(
        clippy::infinite_loop,
        reason = "the watcher lives as long as the agent"
    )]
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(State {
            seen: NSPasteboard::generalPasteboard().changeCount(),
            ..State::default()
        }));
        let polled = Arc::clone(&state);

        thread::spawn(move || {
            loop {
                thread::sleep(POLL);
                let board = NSPasteboard::generalPasteboard();
                let count = board.changeCount();
                let mut state = polled.lock().unwrap_or_else(PoisonError::into_inner);

                if count == state.seen {
                    continue;
                }

                state.seen = count;

                let Some(text) = (unsafe { board.stringForType(NSPasteboardTypeString) }) else {
                    continue;
                };

                let text = text.to_string();
                state
                    .watchers
                    .retain(|(_, tx)| tx.send(FromAgent::Clipboard(text.clone())).is_ok());
            }
        });

        Self(state)
    }

    pub fn watch(&self, tx: Sender<FromAgent>) -> Watch {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let id = state.next_id;
        state.next_id += 1;
        state.watchers.push((id, tx));

        Watch {
            id,
            state: Arc::clone(&self.0),
        }
    }

    pub fn set(&self, text: &str) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let board = NSPasteboard::generalPasteboard();
        board.clearContents();
        unsafe {
            board.setString_forType(&NSString::from_str(text), NSPasteboardTypeString);
        }
        state.seen = board.changeCount();
    }
}
