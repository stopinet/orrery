//! A pod's Shell tab: a terminal running bash (or sh) in one of its
//! containers.
//!
//! A shell can change anything in the container, so it is treated as a
//! change: production clusters need Allow changes first, the account must be
//! allowed to exec, and a shell open when production is locked again is
//! closed.
//!
//! A container without a shell (distroless images) can get a debug
//! container: an ephemeral container with a shell and tools, sharing its
//! processes (`kubectl debug -it --target`). It counts as a change too.

use std::cell::Cell;

use gpui_kit::component::dialog::DialogId;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::{WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::ObjectKey;
use orrery_core::object::ContainerState;

use crate::actions::open_unlock;
use crate::state::AppState;
use crate::terminal::TerminalView;
use crate::theme::*;
use crate::widgets::*;

pub struct ShellPanel {
    state: Entity<AppState>,
    pod: ObjectKey,
    /// The chosen container; the first running one until picked.
    container: Option<String>,
    terminal: Option<Entity<TerminalView>>,
    /// The container the open (or last) terminal runs in.
    opened_in: String,
    /// Whether that terminal is a debug container's shell.
    opened_debug: bool,
    /// A debug container being added: its image, until it runs or fails.
    starting_debug: Option<(String, Task<()>)>,
    /// Why the last debug container could not start.
    debug_error: Option<String>,
    /// Why the last shell was closed by Orrery, not by the shell.
    closed: Option<&'static str>,
    /// Watches the open terminal, so the tab shows when its shell ends.
    _terminal_sub: Option<Subscription>,
    _subs: Vec<Subscription>,
}

impl ShellPanel {
    pub fn new(state: Entity<AppState>, pod: ObjectKey, cx: &mut Context<Self>) -> Self {
        let subs = vec![cx.observe(&state, |this: &mut Self, _, cx| {
            this.close_if_blocked(cx);
            cx.notify();
        })];
        Self {
            state,
            pod,
            container: None,
            terminal: None,
            opened_in: String::new(),
            opened_debug: false,
            starting_debug: None,
            debug_error: None,
            closed: None,
            _terminal_sub: None,
            _subs: subs,
        }
    }

    /// The pod's containers that can run a shell: app containers and native
    /// sidecars, not finished init containers.
    fn containers(&self, cx: &App) -> Vec<(String, bool)> {
        let store = &self.state.read(cx).store;
        store
            .get(&self.pod)
            .and_then(|o| {
                o.pod().map(|p| {
                    p.containers
                        .iter()
                        .filter(|c| c.serves())
                        .map(|c| {
                            let running = matches!(c.state, ContainerState::Running { .. });
                            (c.name.clone(), running)
                        })
                        .collect()
                })
            })
            .unwrap_or_default()
    }

    /// Debug containers whose shell still runs, to attach to again.
    fn attachable(&self, cx: &App) -> Vec<String> {
        let store = &self.state.read(cx).store;
        store
            .get(&self.pod)
            .and_then(|o| o.pod().map(|p| p.attachable.clone()))
            .unwrap_or_default()
    }

    fn chosen(&self, cx: &App) -> Option<String> {
        let containers = self.containers(cx);
        self.container
            .clone()
            .filter(|c| containers.iter().any(|(n, _)| n == c))
            .or_else(|| {
                containers
                    .iter()
                    .find(|(_, running)| *running)
                    .or(containers.first())
                    .map(|(n, _)| n.clone())
            })
    }

    fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(container) = self.chosen(cx) else {
            return;
        };
        self.show(container, false, window, cx);
    }

    /// Opens a terminal on `container`: a new shell in it, or for a debug
    /// container, its own shell.
    fn show(
        &mut self,
        container: String,
        debug: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let manager = self.state.read(cx).manager.clone();
        let pod = self.pod.clone();
        let name = container.clone();
        let terminal = cx.new(|cx| {
            TerminalView::new(
                move |cols, rows| {
                    if debug {
                        manager.attach_debug(&pod, &name, cols, rows)
                    } else {
                        manager.open_shell(&pod, &name, cols, rows)
                    }
                },
                cx,
            )
        });
        // The tab shows whether the shell is still running.
        self._terminal_sub = Some(cx.observe(&terminal, |_, _, cx| cx.notify()));
        let focus = terminal.read(cx).focus_handle().clone();
        window.focus(&focus, cx);
        self.terminal = Some(terminal);
        self.opened_in = container;
        self.opened_debug = debug;
        self.closed = None;
        self.debug_error = None;
        cx.notify();
    }

    /// Adds a debug container running `image` beside container `target`
    /// (the one the dialog named) and opens its shell once it runs.
    fn start_debug(
        &mut self,
        image: String,
        target: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let manager = self.state.read(cx).manager.clone();
        let started = manager.start_debug(&self.pod, &target, &image);
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = started
                .await
                .unwrap_or_else(|_| Err("The debug container was abandoned".into()));
            let _ = this.update_in(cx, |this, window, cx| {
                this.starting_debug = None;
                match result {
                    Ok(name) => this.show(name, true, window, cx),
                    Err(why) => this.debug_error = Some(why),
                }
                cx.notify();
            });
        });
        self.debug_error = None;
        self.starting_debug = Some((image, task));
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.terminal = None;
        self._terminal_sub = None;
        cx.notify();
    }

    /// Ends a running shell once production is locked again. A passing
    /// reconnect of the cluster's watches leaves it alone: the shell has its
    /// own connection, and says so itself if that breaks.
    fn close_if_blocked(&mut self, cx: &mut Context<Self>) {
        let running = self
            .terminal
            .as_ref()
            .is_some_and(|t| t.read(cx).ended().is_none());
        let cluster = &self.pod.cluster;
        let locked = orrery_core::actions::needs_unlock(cluster)
            && !self.state.read(cx).manager.changes_allowed(cluster);
        if running && locked {
            self.close(cx);
            self.closed = Some("Production is read-only until you allow changes");
        }
    }
}

impl Render for ShellPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let manager = self.state.read(cx).manager.clone();
        let blocked = manager.shell_blocked(&self.pod);
        let containers = self.containers(cx);
        let chosen = self.chosen(cx);
        let ended = self
            .terminal
            .as_ref()
            .and_then(|t| t.read(cx).ended().map(|why| why.map(str::to_string)));
        let running = self.terminal.is_some() && ended.is_none();

        let mut bar = h_flex().gap(px(8.)).flex_wrap();
        // Containers to pick, when there is a choice.
        if containers.len() > 1 {
            for (name, is_running) in &containers {
                let on = chosen.as_deref() == Some(name.as_str());
                let name = name.clone();
                bar = bar.child(
                    h_flex()
                        .id(SharedString::from(format!("shell-ctr-{name}")))
                        .role(Role::Button)
                        .aria_label(format!("Container {name}"))
                        .aria_selected(on)
                        .h(px(28.))
                        .px(px(10.))
                        .gap(px(6.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(c(if on { ACCENT } else { CONTROL_BORDER }))
                        .bg(c(CONTROL_BG))
                        .text_size(px(12.5))
                        .text_color(c(if *is_running { TEXT } else { MUTED }))
                        .cursor_pointer()
                        .child(mono().child(name.clone()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.container = Some(name.clone());
                            cx.notify();
                        })),
                );
            }
        }
        let label = if self.terminal.is_some() && chosen.as_deref() == Some(&self.opened_in) {
            "Reconnect"
        } else {
            "Open shell"
        };
        // While a debug container starts, its shell is about to open here.
        let open_blocked = blocked.clone().or_else(|| {
            self.starting_debug
                .as_ref()
                .map(|_| "A debug container is starting".to_string())
        });
        let can_open = open_blocked.is_none() && chosen.is_some();
        // While the shell runs, Open is offered only for another container.
        let same = chosen.as_deref() == Some(self.opened_in.as_str());
        bar = bar.when(!(running && same), |bar| {
            bar.child(match (&open_blocked, can_open) {
                (_, true) => primary_btn("shell-open", label)
                    .h(px(28.))
                    .on_click(cx.listener(|this, _, window, cx| this.open(window, cx)))
                    .into_any_element(),
                (Some(why), false) => {
                    let why = SharedString::from(why.clone());
                    disabled_btn("shell-open", label)
                        .h(px(28.))
                        .aria_description(why.clone())
                        .tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(why.clone())
                                .build(window, cx)
                        })
                        .into_any_element()
                }
                (None, false) => disabled_btn("shell-open", label)
                    .h(px(28.))
                    .into_any_element(),
            })
        });
        // A debug container, for containers without a shell (or tools). Not
        // while a shell runs: the debug shell would take its place.
        let debug_blocked = manager.debug_blocked(&self.pod);
        // Debug containers whose shell was closed but still runs.
        if self.starting_debug.is_none() && !running && debug_blocked.is_none() {
            for name in self.attachable(cx) {
                let label = format!("Reattach {name}");
                bar = bar.child(
                    btn(SharedString::from(format!("shell-reattach-{name}")), label)
                        .h(px(28.))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.show(name.clone(), true, window, cx)
                        })),
                );
            }
        }
        if self.starting_debug.is_none() && !running && chosen.is_some() {
            bar = bar.child(match debug_blocked {
                None => {
                    let panel = cx.entity();
                    let target = chosen.clone().unwrap_or_default();
                    btn("shell-debug", "Debug container…")
                        .h(px(28.))
                        .on_click(move |_, window, cx| {
                            open_debug(panel.clone(), target.clone(), window, cx)
                        })
                        .into_any_element()
                }
                Some(why) => {
                    let why = SharedString::from(why);
                    disabled_btn("shell-debug", "Debug container…")
                        .h(px(28.))
                        .aria_description(why.clone())
                        .tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(why.clone())
                                .build(window, cx)
                        })
                        .into_any_element()
                }
            });
        }
        if running {
            bar = bar.child(
                btn("shell-close", "Close")
                    .h(px(28.))
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            );
        }
        // macOS: whether Option types characters or is Meta (Linux and
        // Windows always treat Alt as Meta; AltGr types either way).
        if cfg!(target_os = "macos") {
            let meta = crate::terminal::option_as_meta(cx);
            bar = bar.child(
                h_flex()
                    .id("shell-option-meta")
                    .role(Role::Switch)
                    .aria_label("Option as Meta")
                    .aria_toggled(if meta {
                        accesskit::Toggled::True
                    } else {
                        accesskit::Toggled::False
                    })
                    .h(px(28.))
                    .px(px(10.))
                    .gap(px(6.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(c(if meta { ACCENT } else { CONTROL_BORDER }))
                    .bg(c(CONTROL_BG))
                    .text_size(px(12.5))
                    .text_color(c(if meta { TEXT } else { MUTED }))
                    .cursor_pointer()
                    .child(if meta {
                        "Option as Meta: on"
                    } else {
                        "Option as Meta: off"
                    })
                    .tooltip(|window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(
                            "On: Option+letter sends Escape and the letter (word moves in \
                             bash). Off: Option types the character your layout makes, \
                             such as [ or @.",
                        )
                        .build(window, cx)
                    })
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.set_global(crate::terminal::OptionAsMeta(!meta));
                        cx.notify();
                    })),
            );
        }
        // Production: allowing changes is offered right here.
        let locked = orrery_core::actions::needs_unlock(&self.pod.cluster)
            && !manager.changes_allowed(&self.pod.cluster);
        if locked {
            let state = self.state.clone();
            let cluster = self.pod.cluster.clone();
            bar = bar.child(btn("shell-unlock", "Allow changes…").h(px(28.)).on_click(
                move |_, window, cx| open_unlock(state.clone(), cluster.clone(), window, cx),
            ));
        }
        let debug_status = match (&self.starting_debug, &self.debug_error) {
            (Some((image, _)), _) => {
                Some((format!("Starting a debug container ({image})…"), MUTED))
            }
            (None, Some(why)) => Some((why.clone(), WARNING)),
            _ => None,
        };
        let status: Option<(String, u32)> = match (&ended, self.closed, &blocked) {
            (Some(Some(why)), _, _) => Some((why.clone(), WARNING)),
            (Some(None), _, _) => Some(("The shell exited".into(), MUTED)),
            (None, Some(why), _) if self.terminal.is_none() => {
                Some((format!("Shell closed: {why}"), WARNING))
            }
            (None, _, Some(why)) if self.terminal.is_none() => Some((why.clone(), MUTED)),
            _ => None,
        };
        // A shell that ended before writing anything never started: its
        // reason is shown in place of an empty terminal.
        let shown = self
            .terminal
            .as_ref()
            .filter(|t| ended.is_none() || t.read(cx).had_output());
        let status = status.filter(|_| shown.is_some() || self.terminal.is_none());
        let status = debug_status.or(status);

        let body: AnyElement = match (shown, &ended) {
            (Some(t), _) => div()
                .size_full()
                .rounded(px(8.))
                .border_1()
                .border_color(c(BORDER))
                .overflow_hidden()
                .child(t.clone())
                .into_any_element(),
            (None, Some(why)) => empty_state(
                "Could not open a shell",
                match why.as_deref() {
                    Some(orrery_kube::NO_SHELL) => format!(
                        "{}. Debug container… adds one with a shell and tools that sees \
                         this container's processes.",
                        orrery_kube::NO_SHELL
                    ),
                    Some(why) => why.to_string(),
                    None => "The shell exited at once.".into(),
                },
            )
            .into_any_element(),
            (None, None) if containers.is_empty() => empty_state(
                "No containers",
                "This pod has no container to open a shell in.",
            )
            .into_any_element(),
            (None, None) => empty_state(
                "No shell open",
                "Opens bash (or sh) in the container. What you type runs there, \
                 with the container's own permissions.",
            )
            .into_any_element(),
        };
        v_flex()
            .size_full()
            .gap(px(10.))
            .child(bar)
            .when_some(status, |d, (text, color)| {
                d.child(
                    LiveRegion::new(("shell-status", cx.entity_id()), text)
                        .when(color == WARNING, |r| r.assertive())
                        .text_size(px(12.5))
                        .text_color(c(color))
                        .line_clamp(2),
                )
            })
            .child(div().flex_1().min_h_0().child(body))
    }
}

/// Asks which image the debug container runs, and adds it.
fn open_debug(panel: Entity<ShellPanel>, target: String, window: &mut Window, cx: &mut App) {
    let form = cx.new(|cx| DebugForm::new(panel, target, window, cx));
    let first = Cell::new(true);
    let id = window.open_dialog(cx, {
        let form = form.clone();
        move |dialog, window, cx| {
            if first.replace(false) {
                let input = form.read(cx).image.clone();
                input.update(cx, |i, cx| i.focus(window, cx));
            }
            dialog
                .title("Add a debug container?")
                .w(px(520.))
                .on_ok(|_, _, _| false)
                .child(form.clone())
        }
    });
    form.update(cx, |f, _| f.dialog_id = Some(id));
}

struct DebugForm {
    panel: Entity<ShellPanel>,
    target: String,
    image: Entity<InputState>,
    dialog_id: Option<DialogId>,
    _sub: Subscription,
}

impl DebugForm {
    fn new(
        panel: Entity<ShellPanel>,
        target: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let image = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(orrery_kube::DEFAULT_DEBUG_IMAGE, window, cx);
            input
        });
        let sub = cx.subscribe_in(
            &image,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.start(window, cx),
                _ => {}
            },
        );
        Self {
            panel,
            target,
            image,
            dialog_id: None,
            _sub: sub,
        }
    }

    fn close(&self, window: &mut Window, cx: &mut App) {
        if let Some(id) = self.dialog_id {
            window.close_dialog_by_id(id, cx);
        }
    }

    fn chosen_image(&self, cx: &App) -> Option<String> {
        let image = self.image.read(cx).value().trim().to_string();
        (!image.is_empty() && !image.contains(char::is_whitespace)).then_some(image)
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(image) = self.chosen_image(cx) {
            let target = self.target.clone();
            self.panel
                .update(cx, |p, cx| p.start_debug(image, target, window, cx));
            self.close(window, cx);
        }
    }
}

impl Render for DebugForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ok = self.chosen_image(cx).is_some();
        v_flex()
            .gap(px(12.))
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(c(TEXT_SOFT))
                    .child(format!(
                        "Adds a container with a shell and tools to this pod, seeing the processes \
                 of {}. You are attached to its shell; closing the view leaves it running, to \
                 reattach, and `exit` ends it. Debug containers cannot be removed: it stays in \
                 the pod, stopped, until the pod is replaced.",
                        self.target
                    )),
            )
            .child(caption("Image"))
            .child(Input::new(&self.image))
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        btn("debug-cancel", "Cancel")
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    )
                    .child(if ok {
                        primary_btn("debug-ok", "Add debug container")
                            .on_click(cx.listener(|this, _, window, cx| this.start(window, cx)))
                    } else {
                        disabled_btn("debug-ok", "Add debug container")
                    }),
            )
    }
}
