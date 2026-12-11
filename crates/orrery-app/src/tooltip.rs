//! Managed beyond-window tooltips backed by [`gpui_kit::base::TooltipOverlay`].
//!
//! GPUI's native `StatefulInteractiveElement::tooltip` paints directly into the
//! main window and clamps to window bounds. Routing Orrery's tooltips through a
//! [`gpui_kit::base::RootPlugin`] backed by `TooltipOverlay` opts them into
//! `gpui-fast`'s `beyond_window` popup layer so tooltips near window edges or
//! inside narrow split panes are not clipped.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use gpui_kit::base::{ElementExt as _, Root, RootPlugin, TooltipOverlay, TooltipRequest};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::*;

/// Maximum tooltip width so long error messages and descriptions wrap cleanly.
const MAX_TOOLTIP_WIDTH: f32 = 420.;

/// Registers Orrery's per-window tooltip overlay plugin. Call once during
/// startup after [`gpui_kit::init`] and before opening windows.
pub fn init(cx: &mut App) {
    Root::register_plugin::<TooltipHost>(cx, TooltipHost::new);
}

#[derive(Default)]
struct TooltipLifetime(Rc<()>);

#[derive(Default)]
struct TooltipTrigger {
    id: Option<GlobalElementId>,
    lifetime: Weak<()>,
    bounds: Bounds<Pixels>,
}

struct TooltipHost {
    overlay: Entity<TooltipOverlay>,
    hovered_trigger: Option<GlobalElementId>,
    trigger_lifetime: Weak<()>,
    /// Bounds of the tooltip trigger last pressed; its tooltip stays dismissed
    /// until the pointer leaves those bounds.
    pressed_trigger: Option<Bounds<Pixels>>,
    _observe_activation: Subscription,
}

impl TooltipHost {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let _observe_activation = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.hide_all(cx);
            }
        });
        Self {
            overlay: cx.new(|_| TooltipOverlay::new()),
            hovered_trigger: None,
            trigger_lifetime: Weak::new(),
            pressed_trigger: None,
            _observe_activation,
        }
    }

    fn hide_all(&mut self, cx: &mut Context<Self>) {
        let had_press = self.pressed_trigger.take().is_some();
        self.hovered_trigger = None;
        self.trigger_lifetime = Weak::new();
        self.overlay.update(cx, |overlay, cx| overlay.hide(cx));
        if had_press {
            cx.notify();
        }
    }

    fn entity(window: &Window, cx: &App) -> Option<Entity<Self>> {
        window.root::<Root>().flatten()?.read(cx).plugin::<Self>()
    }

    /// Hover listeners run in reverse paint order, so a new trigger can enter
    /// before the previous one leaves. Only the active trigger may request a
    /// hide.
    fn overlay_for_trigger(
        trigger: &GlobalElementId,
        lifetime: Weak<()>,
        hovered: bool,
        window: &Window,
        cx: &mut App,
    ) -> Option<Entity<TooltipOverlay>> {
        Self::entity(window, cx)?.update(cx, |state, _| {
            if hovered {
                state.hovered_trigger = Some(trigger.clone());
                state.trigger_lifetime = lifetime;
            } else if state.hovered_trigger.as_ref() == Some(trigger) {
                state.hovered_trigger = None;
                state.trigger_lifetime = Weak::new();
            } else {
                return None;
            }
            Some(state.overlay.clone())
        })
    }

    /// Dismisses a tooltip if the hovered trigger disappeared from the element
    /// tree (e.g. a button removed by clicking or a row scrolled/filtered out).
    fn dismiss_removed_tooltip(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(trigger) = self.hovered_trigger.clone() else {
            return;
        };
        let state = cx.weak_entity();
        window.defer(cx, move |_, cx| {
            let _ = state.update(cx, |state, cx| {
                if state.hovered_trigger.as_ref() != Some(&trigger)
                    || state.trigger_lifetime.upgrade().is_some()
                {
                    return;
                }
                state.hovered_trigger = None;
                state.trigger_lifetime = Weak::new();
                state.overlay.update(cx, |overlay, cx| overlay.hide(cx));
            });
        });
    }

    fn press_trigger(bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        if let Some(entity) = Self::entity(window, cx) {
            entity.update(cx, |state, cx| {
                state.pressed_trigger = Some(bounds);
                state.overlay.update(cx, |overlay, cx| overlay.hide(cx));
                cx.notify();
            });
        }
    }

    fn is_trigger_pressed(bounds: Bounds<Pixels>, window: &Window, cx: &App) -> bool {
        Self::entity(window, cx)
            .is_some_and(|entity| entity.read(cx).pressed_trigger == Some(bounds))
    }

    fn press_listener(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let bounds = self.pressed_trigger?;
        let state = cx.entity().downgrade();
        Some(canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase != DispatchPhase::Capture || bounds.contains(&event.position) {
                        return;
                    }
                    let _ = state.update(cx, |state, cx| {
                        if state.pressed_trigger == Some(bounds) {
                            state.pressed_trigger = None;
                            cx.notify();
                        }
                    });
                });
            },
        ))
    }
}

impl RootPlugin for TooltipHost {
    fn prepare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_removed_tooltip(window, cx);
    }

    fn has_open_layers(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for TooltipHost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .absolute()
            .inset_0()
            .child(self.overlay.clone())
            .children(self.press_listener(cx))
    }
}

/// Extension trait adding beyond-window text tooltips to any stateful element
/// without conflicting with its own `.on_hover(...)` handler.
pub trait TooltipExt: StatefulInteractiveElement + gpui_kit::base::ElementExt + Sized {
    /// Shows a managed tooltip with `text` when this element is hovered.
    fn tooltip_text(self, text: impl Into<SharedString>) -> Self {
        let text: SharedString = text.into();
        let trigger = Rc::new(RefCell::new(TooltipTrigger::default()));
        let trigger_writer = trigger.clone();
        let hover_trigger = trigger.clone();
        let press_trigger = trigger;

        // Attach hover/prepaint/press listeners to a transparent, non-occluding
        // sensor child so callers that also set `.on_hover(...)` on the parent
        // (such as graph nodes) never trip GPUI's single-hover-listener assert.
        self.child(
            div()
                .id("orrery-tooltip-sensor")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .on_prepaint(move |bounds, window, _| {
                    let id =
                        window.with_global_id("orrery-tooltip-trigger".into(), |id, _| id.clone());
                    let lifetime =
                        window.with_element_state(&id, |state: Option<TooltipLifetime>, _| {
                            let state = state.unwrap_or_default();
                            (Rc::downgrade(&state.0), state)
                        });
                    *trigger_writer.borrow_mut() = TooltipTrigger {
                        id: Some(id),
                        lifetime,
                        bounds,
                    };
                })
                .on_hover(move |hovered, window, cx| {
                    let trigger = hover_trigger.borrow();
                    let Some(id) = trigger.id.as_ref() else {
                        return;
                    };
                    let bounds = trigger.bounds;
                    if *hovered && TooltipHost::is_trigger_pressed(bounds, window, cx) {
                        return;
                    }
                    if let Some(overlay) = TooltipHost::overlay_for_trigger(
                        id,
                        trigger.lifetime.clone(),
                        *hovered,
                        window,
                        cx,
                    ) {
                        if *hovered {
                            let text = text.clone();
                            overlay.update(cx, |overlay, cx| {
                                let request = TooltipRequest::new(bounds, move |window, cx| {
                                    Tooltip::new(text.clone())
                                        .max_w(px(MAX_TOOLTIP_WIDTH))
                                        .build(window, cx)
                                });
                                overlay.request_show(request, window, cx);
                            });
                        } else {
                            overlay.update(cx, |overlay, cx| {
                                overlay.request_hide(window, cx);
                            });
                        }
                    }
                })
                .capture_any_mouse_down(move |_, window, cx| {
                    let trigger = press_trigger.borrow();
                    if trigger.id.is_some() {
                        TooltipHost::press_trigger(trigger.bounds, window, cx);
                    }
                }),
        )
    }
}

impl<E: StatefulInteractiveElement + gpui_kit::base::ElementExt> TooltipExt for E {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::rust_2024::test;

    #[test]
    fn gpui_fast_backend_is_selected() {
        const {
            assert!(
                gpui_kit::GPUI_FAST,
                "orrery-app expects gpui-kit's gpui-fast backend for beyond-window popups"
            );
        }
    }

    #[test]
    fn tooltip_text_composes_with_parent_hover_and_click() {
        // Ensures TooltipExt attaches its hover listener to a sensor child
        // rather than colliding with a parent element's own `.on_hover(...)`.
        let _el = div()
            .id("node-with-hover")
            .tooltip_text("Reconcile failed")
            .on_hover(|_, _, _| {})
            .on_click(|_, _, _| {});
    }
}
