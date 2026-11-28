use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use loophole_vm::argv::{DRIVER_DRIVE, INSTALL_DRIVE};
use loophole_vm::qmp::{Command, KeyValue};
use loophole_vm::{Capture, RunPaths, VmConfig};
use slint::{CloseRequestResponse, ComponentHandle as _, ModelRc};

use super::{Manager, State, Target, Viewer, present};
use crate::screen::{Endpoint, Options, Screen};
use crate::viewer_window;

fn screen_options(cfg: &VmConfig) -> Options {
    Options {
        resolution: cfg.display.resolution.map(|r| (r.width, r.height)),
        refresh: cfg.display.refresh_hz.map(f64::from),
        log_stats: false,
        capture: cfg.display.capture,
        mute_unfocused: cfg.mute_unfocused().then(|| cfg.name.clone()),
    }
}

fn close(viewer: Viewer) {
    Screen::detach(&viewer.screen);
    slint::Timer::single_shot(Duration::ZERO, move || drop(viewer));
}

impl Manager {
    pub fn close_viewers(&self) {
        if let Some(v) = &self.viewer {
            Screen::detach(&v.screen);
        }
    }

    pub(super) fn open_viewer(this: &Rc<RefCell<Self>>, name: &str) {
        let shown = {
            let mut m = this.borrow_mut();

            if m.vm(name).is_none() && m.remote(name).is_none() {
                return;
            }

            m.viewer.as_mut().map(|v| {
                let switched = (v.name != name).then(|| {
                    name.clone_into(&mut v.name);
                    v.attached = false;
                    v.ui.set_vm_name(name.into());
                    v.ui.set_message("".into());
                    v.screen.clone()
                });

                (v.ui.clone_strong(), switched)
            })
        };

        if let Some((ui, switched)) = shown {
            if let Some(screen) = switched {
                Screen::detach(&screen);
                this.borrow().refresh_model();
                Self::sync(this);
            }

            present(ui.window());
            return;
        }

        let ui = match viewer_window() {
            Ok(ui) => ui,
            Err(e) => {
                this.borrow().message(&format!("{e:#}"));
                return;
            },
        };

        ui.set_vm_name(name.into());
        ui.set_vms(ModelRc::from(this.borrow().model.clone()));
        let screen = Screen::install(&ui, Options::default());

        let weak = Rc::downgrade(this);
        screen.borrow_mut().set_on_gone(move || {
            let Some(m) = weak.upgrade() else { return };

            if let Some(v) = m.borrow_mut().viewer.as_mut() {
                v.attached = false;
            }

            let weak = weak.clone();
            slint::Timer::single_shot(Duration::from_secs(1), move || {
                if let Some(m) = weak.upgrade() {
                    Self::sync(&m);
                }
            });
        });

        macro_rules! on_vm {
            ($setter:ident, |$m:ident, $vm:ident $(, $arg:ident)*| $body:expr) => {{
                on!(this, ui, $setter, |$m $(, $arg)*| {
                    let current = $m.borrow().viewer.as_ref().map(|v| v.name.clone());

                    if let Some(current) = current {
                        let $vm = current.as_str();
                        $body
                    }
                });
            }};
        }
        on_vm!(on_start, |m, vm| Self::start(&m, vm));
        on_vm!(on_shutdown, |m, vm| m
            .borrow()
            .command(vm, Command::SystemPowerdown));
        on_vm!(on_force_off, |m, vm| m.borrow().command(vm, Command::Quit));
        on_vm!(on_pause, |m, vm| m.borrow().command(vm, Command::Stop));
        on_vm!(on_resume, |m, vm| m.borrow().command(vm, Command::Cont));
        on_vm!(on_reset, |m, vm| m
            .borrow()
            .command(vm, Command::SystemReset));
        on_vm!(on_ctrl_alt_del, |m, vm| m.borrow().command(
            vm,
            Command::SendKey {
                keys: ["ctrl", "alt", "delete"].map(KeyValue::Qcode).into(),
            }
        ));
        on_vm!(on_eject_install_media, |m, vm| Self::change_media(
            &m,
            vm,
            |cfg, _| {
                cfg.media.install = None;
                Some((INSTALL_DRIVE, None))
            }
        ));
        on_vm!(on_set_driver_disc, |m, vm, on| Self::change_media(
            &m,
            vm,
            |cfg, tools| {
                let disc = tools.driver_disc.clone()?;
                cfg.media.driver_disc = on;
                Some((DRIVER_DRIVE, on.then_some(disc)))
            }
        ));
        on_vm!(on_settings, |m, vm| Self::open_settings(
            &m,
            Target::Vm(vm.to_owned())
        ));

        on!(this, ui, on_select, |m, vm| Self::open_viewer(&m, &vm));

        let weak = Rc::downgrade(this);
        ui.window().on_close_requested(move || {
            if let Some(m) = weak.upgrade() {
                let viewer = m.borrow_mut().viewer.take();

                if let Some(viewer) = viewer {
                    close(viewer);
                }
            }

            CloseRequestResponse::HideWindow
        });

        {
            let mut m = this.borrow_mut();
            m.viewer = Some(Viewer {
                name: name.to_owned(),
                ui: ui.clone_strong(),
                screen,
                attached: false,
            });
            m.refresh_model();
        }
        present(ui.window());
        Self::sync(this);
    }

    pub(super) fn close_viewer(&mut self, name: &str) {
        if self.viewer.as_ref().is_some_and(|v| v.name == name)
            && let Some(viewer) = self.viewer.take()
        {
            let _ = viewer.ui.hide();
            close(viewer);
        }
    }

    pub(super) fn sync_viewers(this: &Rc<RefCell<Self>>) {
        let mut attach = Vec::new();
        let mut remote_attach = Vec::new();
        let mut detach = Vec::new();
        let mut mute = Vec::new();
        {
            let mut m = this.borrow_mut();
            let m = &mut *m;

            if let Some(v) = &mut m.viewer {
                if let Some(remote) = m.remotes.iter().find(|r| r.name == v.name) {
                    if !v.attached {
                        remote_attach.push((v.screen.clone(), remote.clone()));
                        v.attached = true;
                    }
                } else {
                    let vm = m.vms.iter().find(|vm| vm.cfg.name == v.name);
                    let state = vm.map_or(State::Stopped, |vm| vm.state);

                    if state.running() && !v.attached {
                        if let Some(vm) = vm {
                            attach.push((v.screen.clone(), vm.cfg.clone()));
                        }
                    } else if state.running() && v.attached {
                        if let Some(vm) = vm {
                            mute.push((
                                v.screen.clone(),
                                vm.cfg.mute_unfocused().then(|| vm.cfg.name.clone()),
                            ));
                        }
                    } else if !state.running() && v.attached {
                        detach.push(v.screen.clone());
                    }

                    v.attached = state.running();

                    if !v.attached {
                        v.ui.set_placeholder(
                            if state == State::Starting {
                                format!("Starting {}…", v.name)
                            } else {
                                format!("{} is not running", v.name)
                            }
                            .into(),
                        );
                    }
                }
            }
        }

        for screen in detach {
            Screen::detach(&screen);
        }

        for (screen, cfg) in attach {
            let run = RunPaths::new(&cfg.name);
            screen.borrow_mut().set_options(screen_options(&cfg));
            Screen::attach(
                &screen,
                Endpoint::Qemu {
                    qmp: run.qmp(),
                    clipboard: cfg.clipboard().then(|| run.clipboard()),
                },
            );
        }

        for (screen, remote) in remote_attach {
            screen.borrow_mut().set_options(Options {
                capture: Capture::Never,
                ..Options::default()
            });
            Screen::attach(&screen, Endpoint::Remote(remote));
        }

        for (screen, name) in mute {
            screen.borrow_mut().set_mute_unfocused(name);
        }
    }
}
