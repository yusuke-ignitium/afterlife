use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

use afterlife_design::{SpacePx, UiStyle};
use gpui::{
    App, Background, Bounds, ClickEvent, Context, CursorStyle, Entity, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, MouseMoveEvent, ParentElement, Pixels, Render,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, div, particle_wave_with,
    prelude::FluentBuilder, px,
};

use crate::{
    app::{
        confirm::{CONFIRM_AUTO_DISARM_MS, ConfirmPressOutcome, ConfirmState},
        lifecycle::CloseWindow,
        motion::UiMotion,
        state::{AppState, GlassParamKey, TabId},
        window_state::{WindowStateStore, capture_window_state, clamp_detail_height},
    },
    components::top_bar::render_top_bar,
    perf::PerfSession,
    views::{
        appearance_drawer::render_appearance_drawer,
        artifact_preview::render_artifact_preview,
        guard_view::render_guard_tab,
        inspector_popover::render_inspector_popover,
        templates_view::render_templates_tab,
        workspace::{districts_pane::render_right_districts_pane, left_pane::render_left_pane},
    },
};

#[derive(Clone, Copy)]
pub struct DetailResizeDrag {
    pub start_mouse_y: f32,
    pub start_height: f32,
}

const LEFT_PANE_CHROME_HEIGHT_PX: f32 = 112.0;

pub struct AfterlifeApp {
    pub state: Entity<AppState>,
    pub perf: Option<PerfSession>,
    pub motion: UiMotion,
    pub confirm: ConfirmState,
    pub active_slider: Option<(GlassParamKey, Rc<Cell<Bounds<Pixels>>>)>,
    pub slider_bounds: Vec<(GlassParamKey, Rc<Cell<Bounds<Pixels>>>)>,
    pub detail_resize: Option<DetailResizeDrag>,
    window_store: Option<WindowStateStore>,
    _bounds_subscription: Subscription,
    _activation_subscription: Subscription,
    window_save_task: Option<Task<()>>,
    window_active: bool,
    inactive_dim_active: bool,
    inactive_dim_scheduled_secs: Option<u64>,
    inactive_dim_task: Option<Task<()>>,
}

fn current_display_metrics(window: &Window, cx: &App) -> (Option<String>, f32) {
    let display_uuid = window
        .display(cx)
        .and_then(|d| d.uuid().ok())
        .map(|u| u.to_string());
    (display_uuid, window.scale_factor())
}

impl AfterlifeApp {
    pub fn new(
        state: Entity<AppState>,
        perf: Option<PerfSession>,
        window_store: Option<WindowStateStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let slider_bounds = GlassParamKey::ALL
            .iter()
            .map(|&k| (k, Rc::new(Cell::new(Bounds::default()))))
            .collect();
        let (initial_uuid, initial_scale) = current_display_metrics(window, cx);
        state.update(cx, |st, _| {
            st.sync_active_display(initial_uuid, initial_scale);
        });
        let store_for_bounds = window_store.clone();
        let bounds_subscription = cx.observe_window_bounds(window, move |this, window, cx| {
            let (display_uuid, scale_factor) = current_display_metrics(window, cx);
            let display_changed = this
                .state
                .update(cx, |st, _| st.sync_active_display(display_uuid, scale_factor));
            if display_changed {
                cx.notify();
            }
            let Some(ref store) = store_for_bounds else {
                return;
            };
            let detail_h = Some(this.state.read(cx).detail_height);
            let Some(snapshot) = capture_window_state(window, cx, detail_h) else {
                return;
            };
            let store_for_task = store.clone();
            this.window_save_task = Some(cx.spawn(async move |_, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                if let Err(err) = store_for_task.save(&snapshot) {
                    eprintln!("[afterlife-ui] failed to persist window state: {err}");
                }
            }));
        });
        let activation_subscription =
            cx.observe_window_activation(window, move |this, window, cx| {
                this.window_active = window.is_window_active();
                let delay_secs = this.state.read(cx).inactive_fade_delay_secs();
                this.sync_inactive_fade_schedule(delay_secs, cx);
                cx.notify();
            });
        let initial_active = window.is_window_active();
        let initial_delay_secs = state.read(cx).inactive_fade_delay_secs();
        let mut app = Self {
            state,
            perf,
            motion: UiMotion::new(),
            confirm: ConfirmState::new(),
            active_slider: None,
            slider_bounds,
            detail_resize: None,
            window_store,
            _bounds_subscription: bounds_subscription,
            _activation_subscription: activation_subscription,
            window_save_task: None,
            window_active: initial_active,
            inactive_dim_active: false,
            inactive_dim_scheduled_secs: None,
            inactive_dim_task: None,
        };
        app.sync_inactive_fade_schedule(initial_delay_secs, cx);
        app
    }

    fn sync_inactive_fade_schedule(&mut self, delay_secs: Option<u64>, cx: &mut Context<Self>) {
        let Some(secs) = delay_secs else {
            self.inactive_dim_task = None;
            self.inactive_dim_scheduled_secs = None;
            self.inactive_dim_active = false;
            return;
        };
        if self.window_active {
            self.inactive_dim_task = None;
            self.inactive_dim_scheduled_secs = None;
            self.inactive_dim_active = false;
            return;
        }
        if self.inactive_dim_active {
            return;
        }
        if self.inactive_dim_scheduled_secs == Some(secs) && self.inactive_dim_task.is_some() {
            return;
        }
        self.inactive_dim_scheduled_secs = Some(secs);
        self.inactive_dim_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(secs))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.inactive_dim_task = None;
                this.inactive_dim_scheduled_secs = None;
                let still_enabled = this.state.read(cx).inactive_fade_delay_secs().is_some();
                if still_enabled && !this.window_active {
                    this.inactive_dim_active = true;
                    cx.notify();
                }
            });
        }));
    }

    pub fn persist_window_state(&self, window: &Window, cx: &App) {
        let Some(ref store) = self.window_store else {
            return;
        };
        let detail_h = Some(self.state.read(cx).detail_height);
        if let Some(snapshot) = capture_window_state(window, cx, detail_h)
            && let Err(err) = store.save(&snapshot)
        {
            eprintln!("[afterlife-ui] failed to persist window state: {err}");
        }
    }

    pub fn apply_slider_at(
        &mut self,
        key: GlassParamKey,
        bounds: &Bounds<Pixels>,
        mouse_x: Pixels,
        cx: &mut Context<Self>,
    ) {
        let w = f32::from(bounds.size.width).max(1.0);
        let rel_x = (f32::from(mouse_x) - f32::from(bounds.origin.x)).clamp(0.0, w);
        let t = (rel_x / w).clamp(0.0, 1.0);
        let (_, min, max, _) = key.spec();
        self.state.update(cx, |st, _| {
            st.set_glass_param(key, min + t * (max - min));
        });
    }

    fn finish_active_slider(&mut self, cx: &mut Context<Self>) {
        if self.active_slider.take().is_some() {
            self.state.read(cx).persist_appearance();
            cx.notify();
        }
    }

    fn finish_detail_resize(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.detail_resize.take().is_some() {
            self.persist_window_state(window, cx);
            cx.notify();
        }
    }

    pub fn disarm_confirm(&mut self, cx: &mut Context<Self>) {
        if self.confirm.disarm(Instant::now()) {
            cx.notify();
        }
    }

    pub fn trigger_confirm_button(
        &mut self,
        key: String,
        on_confirm: impl FnOnce(&mut AppState),
        cx: &mut Context<Self>,
    ) {
        let now = Instant::now();
        match self.confirm.press(key, now) {
            ConfirmPressOutcome::Confirmed => {
                self.state.update(cx, |st, _| {
                    on_confirm(st);
                });
                cx.notify();
            }
            ConfirmPressOutcome::Armed { epoch } => {
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(CONFIRM_AUTO_DISARM_MS))
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        if this.confirm.disarm_if_epoch(epoch, Instant::now()) {
                            cx.notify();
                        }
                    });
                })
                .detach();
                cx.notify();
            }
        }
    }
}

impl Render for AfterlifeApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let render_start = self.perf.as_ref().map(|_| Instant::now());
        let st = self.state.read(cx).clone();
        let clone_us = render_start
            .map(|s| s.elapsed().as_micros() as u64)
            .unwrap_or(0);
        let p = st.palette;

        self.window_active = window.is_window_active();
        self.sync_inactive_fade_schedule(st.inactive_fade_delay_secs(), cx);
        let now = Instant::now();
        let motion = self.motion.sync(&st, self.inactive_dim_active, now);
        let confirm = self.confirm.snapshot(&st, now);
        if motion.animating || confirm.animating {
            window.request_animation_frame();
        }

        if st.style == UiStyle::LiquidGlass {
            let is_power_save = self
                .perf
                .as_ref()
                .is_some_and(|p| p.scenario() == crate::perf::PerfScenario::InactivePowerSave);
            if is_power_save {
                window.set_continuous_present(None, false);
            } else {
                let present_when_inactive =
                    self.perf.is_some() || !st.pause_animation_when_inactive;
                let interval = if self.perf.is_some()
                    && std::env::var_os("AFTERLIFE_PERF_UNCAP").is_some()
                {
                    Duration::from_millis(1)
                } else {
                    Duration::from_millis(14)
                };
                window.set_continuous_present(Some(interval), present_when_inactive);
            }
        } else {
            window.set_continuous_present(None, false);
        }

        let root_bg: Background = match st.style {
            UiStyle::LiquidGlass => particle_wave_with(
                p.window_backdrop,
                p.wave_a,
                p.wave_b,
                st.glass.bg_brightness,
            ),
            UiStyle::Wireframe => p.window_backdrop.into(),
        };
        let viewport_size = window.viewport_size();
        let window_width = f32::from(viewport_size.width);
        let window_height = f32::from(viewport_size.height);
        let left_pane_height = (window_height - LEFT_PANE_CHROME_HEIGHT_PX).max(300.0);
        let is_resizing_detail = self.detail_resize.is_some();
        let ui_opacity = motion.inactive_ui_opacity;
        let tab_opacity = (0.55 + 0.45 * motion.tab_progress) * ui_opacity;
        let tab_offset = (1.0 - motion.tab_progress) * 4.0;

        let root = div()
            .id("afterlife-root")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(root_bg)
            .text_color(p.text_primary)
            .pt(px(40.0))
            .px(SpacePx::S16.px())
            .pb(SpacePx::S16.px())
            .gap(SpacePx::S12.px())
            .when(is_resizing_detail, |d| d.cursor(CursorStyle::ResizeUpDown))
            .on_action(|_: &CloseWindow, window, _| {
                window.remove_window();
            })
            .on_click(cx.listener(|this, ev: &ClickEvent, _, cx| {
                this.disarm_confirm(cx);
                if let ClickEvent::Mouse(mouse) = ev
                    && (mouse.up.position - mouse.down.position).magnitude() > 6.0
                {
                    return;
                }
                let closed = this.state.update(cx, |st, _| {
                    if st.detail_open {
                        st.close_detail();
                        true
                    } else {
                        false
                    }
                });
                if closed {
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.disarm_confirm(cx);
                    let closed = this.state.update(cx, |st, _| {
                        if st.detail_open {
                            st.close_detail();
                            true
                        } else {
                            false
                        }
                    });
                    if closed {
                        cx.notify();
                    }
                }),
            )
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key.as_str() == "escape" {
                    this.disarm_confirm(cx);
                }
            }))
            .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, window, cx| {
                if ev.dragging() {
                    if let Some((key, cell)) = this.active_slider.clone() {
                        let b = cell.get();
                        this.apply_slider_at(key, &b, ev.position.x, cx);
                        cx.notify();
                    }
                    if let Some(drag) = this.detail_resize {
                        let delta = drag.start_mouse_y - f32::from(ev.position.y);
                        let next_h =
                            clamp_detail_height(drag.start_height + delta, left_pane_height);
                        this.state.update(cx, |st, _| {
                            st.detail_height = next_h;
                        });
                        cx.notify();
                    }
                } else {
                    this.finish_active_slider(cx);
                    this.finish_detail_resize(window, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.finish_active_slider(cx);
                    this.finish_detail_resize(window, cx);
                }),
            )
            .child(
                div()
                    .id("window-titlebar-hitbox")
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(40.0))
                    .on_click(|ev: &ClickEvent, window, _| {
                        if ev.click_count() == 2 {
                            window.zoom_window();
                        }
                    }),
            )
            .child(render_top_bar(&st, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .pt(px(tab_offset))
                    .opacity(tab_opacity)
                    .child(match st.active_tab {
                        TabId::Workspace => div()
                            .flex()
                            .flex_row()
                            .flex_1()
                            .min_h(px(0.0))
                            .items_start()
                            .gap(SpacePx::S24.px())
                            .child(render_left_pane(
                                &st,
                                &motion,
                                &confirm,
                                left_pane_height,
                                is_resizing_detail,
                                cx,
                            ))
                            .child(render_right_districts_pane(&st, &motion, window_width, cx))
                            .into_any_element(),
                        TabId::Templates => div()
                            .id("templates-scroll")
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h(px(0.0))
                            .overflow_y_scroll()
                            .restrict_scroll_to_axis()
                            .child(render_templates_tab(&st, cx))
                            .into_any_element(),
                        TabId::Guard => div()
                            .id("guard-scroll")
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h(px(0.0))
                            .overflow_y_scroll()
                            .restrict_scroll_to_axis()
                            .child(render_guard_tab(&st))
                            .into_any_element(),
                    }),
            )
            .when(motion.drawer_progress > 0.005, |d| {
                let drawer_t = motion.drawer_progress;
                d.when(st.settings_open, |d| {
                    d.child(
                        div()
                            .id("appearance-drawer-backdrop")
                            .absolute()
                            .inset_0()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |st, _| {
                                        st.settings_open = false;
                                    });
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |st, _| {
                                        st.settings_open = false;
                                    });
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            ),
                    )
                })
                .child(
                    div()
                        .absolute()
                        .top(px(96.0 - (1.0 - drawer_t) * 8.0))
                        .right(SpacePx::S16.px())
                        .opacity(drawer_t * ui_opacity)
                        .child(render_appearance_drawer(
                            self,
                            &st,
                            &motion,
                            window_height,
                            cx,
                        )),
                )
            })
            .when(motion.inspector_progress > 0.005, |d| {
                let inspector_t = motion.inspector_progress;
                d.when(st.inspector_open, |d| {
                    d.child(
                        div()
                            .id("inspector-popover-backdrop")
                            .absolute()
                            .inset_0()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |st, _| {
                                        st.inspector_open = false;
                                    });
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |st, _| {
                                        st.inspector_open = false;
                                    });
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            ),
                    )
                })
                .child(
                    div()
                        .absolute()
                        .top(px(96.0 - (1.0 - inspector_t) * 8.0))
                        .right(SpacePx::S16.px())
                        .opacity(inspector_t * ui_opacity)
                        .child(render_inspector_popover(&st, &motion, cx)),
                )
            })
            .when_some(st.preview_artifact.as_ref(), |d, preview| {
                d.child(
                    div()
                        .id("artifact-preview-backdrop")
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |st, _| {
                                    st.close_artifact_preview();
                                });
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |st, _| {
                                    st.close_artifact_preview();
                                });
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .child(render_artifact_preview(&st, preview, window_height, cx)),
                )
            });

        if let (Some(perf), Some(start)) = (&self.perf, render_start) {
            perf.record_render(clone_us, start.elapsed().as_micros() as u64);
        }

        root
    }
}
