use anyhow::Result;

use crate::agent::AgentInput;
use crate::keymap::linux_to_qnum;
use crate::proxies::{KeyboardProxy, MouseProxy};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// A Linux evdev key code.
    Key(u32, bool),
    Abs(u32, u32),
    Rel(i32, i32),
    /// A button of `proxies::button`.
    Button(u32, bool),
}

pub enum Sink {
    Qemu {
        keyboard: KeyboardProxy<'static>,
        mouse: MouseProxy<'static>,
    },
    Agent(AgentInput),
}

impl Sink {
    pub async fn send(&mut self, input: Input) -> Result<()> {
        let (keyboard, mouse) = match self {
            Self::Qemu { keyboard, mouse } => (keyboard, mouse),
            Self::Agent(agent) => return agent.send(input),
        };

        match input {
            Input::Key(code, pressed) => {
                let Some(q) = linux_to_qnum(code) else {
                    return Ok(());
                };

                if pressed {
                    keyboard.press(q).await?;
                } else {
                    keyboard.release(q).await?;
                }
            },
            Input::Abs(x, y) => mouse.set_abs_position(x, y).await?,
            Input::Rel(dx, dy) => mouse.rel_motion(dx, dy).await?,
            Input::Button(b, true) => mouse.press(b).await?,
            Input::Button(b, false) => mouse.release(b).await?,
        }

        Ok(())
    }
}
