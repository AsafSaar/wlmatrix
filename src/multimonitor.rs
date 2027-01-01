//! One fullscreen window and software surface per detected monitor.
//! All screens run inside a single winit event loop. Closing or dismissing
//! any managed window exits the entire session, not just that one display.

use super::{App, Config, RenderAssets, BASE_SEED};
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::monitor::MonitorHandle;
use winit::window::WindowId;

const MONITOR_CHECK_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MonitorMode {
    All,
    Active,
}

impl MonitorMode {
    pub(super) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "active" => Some(Self::Active),
            _ => None,
        }
    }
}

/// A None target is the original compositor-selected fullscreen behavior.
/// Keep existing targets during a temporary empty enumeration (e.g. hotplug)
/// rather than repeatedly opening and closing an unassigned fallback window.
/// An initial empty enumeration still produces exactly one usable window.
fn desired_targets<T: Clone + Eq>(
    mode: MonitorMode,
    detected: Vec<T>,
    current: &[Option<T>],
) -> Vec<Option<T>> {
    if mode == MonitorMode::Active {
        return vec![None];
    }
    if detected.is_empty() {
        return if current.is_empty() { vec![None] } else { current.to_vec() };
    }
    let mut targets = Vec::with_capacity(detected.len());
    for monitor in detected {
        let target = Some(monitor);
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    targets
}

/// Keep working screens (and their animation state) when another target fails
/// to open. Failed targets remain missing, so the next refresh retries them.
/// Remove stale targets even on partial failure, and fail only if none remain.
fn reconcile_screens<T: Eq, S>(
    screens: &mut Vec<S>,
    desired: &[T],
    target_of: impl Fn(&S) -> &T,
    mut open: impl FnMut(&T) -> Result<S, String>,
    mut report_failure: impl FnMut(&str),
) -> Result<bool, String> {
    let mut changed = false;
    let mut failures = Vec::new();

    // Open missing windows before dropping old ones.
    for target in desired {
        if screens.iter().any(|screen| target_of(screen) == target) {
            continue;
        }
        match open(target) {
            Ok(screen) => {
                screens.push(screen);
                changed = true;
            }
            Err(error) => {
                report_failure(&error);
                failures.push(error);
            }
        }
    }

    let before = screens.len();
    screens.retain(|screen| desired.contains(target_of(screen)));
    changed |= before != screens.len();

    if screens.is_empty() {
        let detail = failures.join("; ");
        return Err(if detail.is_empty() {
            "no fullscreen windows remain".to_string()
        } else {
            format!("no fullscreen windows remain: {detail}")
        });
    }
    Ok(changed)
}

/// Give each live screen its own nonzero xorshift seed. The first screen
/// retains the upstream seed and the headless PNG/GIF paths are unchanged.
fn screen_seed(serial: u64) -> u64 {
    BASE_SEED.wrapping_mul(serial.wrapping_add(1)).max(1)
}

struct Screen {
    target: Option<MonitorHandle>,
    id: WindowId,
    app: App,
}

pub(super) struct FullscreenApp {
    config: Config,
    assets: RenderAssets,
    screens: Vec<Screen>,
    next_serial: u64,
    next_frame: Instant,
    next_monitor_check: Instant,
    resumed: bool,
    error: Option<String>,
}

impl FullscreenApp {
    pub(super) fn new(config: &Config) -> Self {
        let assets = RenderAssets::new(config);
        let now = Instant::now();
        Self {
            config: config.clone(),
            assets,
            screens: Vec::new(),
            next_serial: 0,
            next_frame: now,
            next_monitor_check: now,
            resumed: false,
            error: None,
        }
    }

    pub(super) fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, error: String) {
        self.error = Some(error);
        event_loop.exit();
    }

    fn refresh_monitors(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let detected: Vec<MonitorHandle> = match self.config.monitor_mode {
            MonitorMode::All => event_loop.available_monitors().collect(),
            MonitorMode::Active => Vec::new(),
        };
        let current: Vec<_> = self.screens.iter().map(|screen| screen.target.clone()).collect();
        let desired = desired_targets(self.config.monitor_mode, detected, &current);
        let config = &self.config;
        let assets = &self.assets;
        let next_serial = &mut self.next_serial;
        let changed = reconcile_screens(
            &mut self.screens,
            &desired,
            |screen| &screen.target,
            |target| {
                let description = match target {
                    Some(monitor) => {
                        let size = monitor.size();
                        let position = monitor.position();
                        format!(
                            "{}: {}x{} at ({}, {}), scale {:.2}",
                            monitor.name().unwrap_or_else(|| "unnamed monitor".to_string()),
                            size.width, size.height, position.x, position.y, monitor.scale_factor()
                        )
                    }
                    None => "compositor-selected monitor".to_string(),
                };
                let mut app = App::from_assets(config, assets, screen_seed(*next_serial));
                let id = app.mount(event_loop, target.clone())
                    .map_err(|err| format!("cannot open {description}: {err}"))?;
                *next_serial = (*next_serial).wrapping_add(1);
                eprintln!("wlmatrix: fullscreen on {description}");
                Ok(Screen { target: target.clone(), id, app })
            },
            |error| eprintln!("wlmatrix: {error}"),
        )?;

        if changed {
            // Mapping/rearranging fullscreen windows may synthesize CursorMoved
            // events. Arm ALL windows together after the complete layout is ready,
            // just like the original 700ms startup grace period.
            let now = Instant::now();
            for screen in &mut self.screens {
                screen.app.start = now;
                screen.app.last = now;
                if let Some(window) = &screen.app.window {
                    window.request_redraw();
                }
            }
            self.next_frame = now;
            eprintln!("wlmatrix: {} fullscreen window(s) active", self.screens.len());
        }
        self.next_monitor_check = Instant::now() + MONITOR_CHECK_INTERVAL;
        Ok(())
    }
}

impl ApplicationHandler for FullscreenApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.resumed = true;
        if let Err(err) = self.refresh_monitors(event_loop) {
            self.fail(event_loop, err);
        }
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        self.resumed = false;
        self.screens.clear();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if event_loop.exiting() {
            return;
        }
        // Ignore queued events from already removed monitors. Each recognized
        // window forwards input/close to the same event_loop.exit() in App.
        if let Some(screen) = self.screens.iter_mut().find(|screen| screen.id == id) {
            screen.app.window_event(event_loop, id, event);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.error.is_some() || event_loop.exiting() {
            return;
        }
        if !self.resumed {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }
        if Instant::now() >= self.next_monitor_check {
            if let Err(err) = self.refresh_monitors(event_loop) {
                self.fail(event_loop, err);
                return;
            }
        }
        let now = Instant::now();
        if now >= self.next_frame {
            self.next_frame = now + Duration::from_millis(1000 / self.config.fps.max(1));
            // One common frame clock, one independent render/update per window.
            // No busy polling and no separate process per monitor.
            for screen in &self.screens {
                if let Some(window) = &screen.app.window {
                    window.request_redraw();
                }
            }
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            self.next_frame.min(self.next_monitor_check),
        ));
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.screens.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GlyphBmp, Layer, MaskData};
    use std::rc::Rc;

    #[test]
    fn all_is_default_and_config_is_overridable() {
        let mut config = Config::default();
        assert_eq!(config.monitor_mode, MonitorMode::All);
        crate::parse_config_text("monitors = \"active\"\n", &mut config);
        assert_eq!(config.monitor_mode, MonitorMode::Active);
        crate::apply_key(&mut config, "monitors", "all");
        assert_eq!(config.monitor_mode, MonitorMode::All);
        crate::apply_key(&mut config, "monitors", "invalid");
        assert_eq!(config.monitor_mode, MonitorMode::All);
        assert_eq!(MonitorMode::parse(" ACTIVE "), Some(MonitorMode::Active));
        assert_eq!(MonitorMode::parse("invalid"), None);
    }

    #[test]
    fn one_target_per_detected_monitor() {
        assert_eq!(desired_targets(MonitorMode::All, vec![1], &[]), vec![Some(1)]);
        assert_eq!(desired_targets(MonitorMode::All, vec![1, 2, 3], &[]), vec![Some(1), Some(2), Some(3)]);
    }

    #[test]
    fn repeated_monitor_handle_is_not_duplicated() {
        assert_eq!(desired_targets(MonitorMode::All, vec![1, 1, 2, 1], &[]), vec![Some(1), Some(2)]);
    }

    #[test]
    fn active_mode_always_uses_one_compositor_selected_window() {
        assert_eq!(desired_targets(MonitorMode::Active, vec![1, 2], &[Some(1)]), vec![None]);
    }

    #[test]
    fn no_initial_monitor_uses_fallback_and_later_recovers() {
        assert_eq!(desired_targets::<i32>(MonitorMode::All, vec![], &[]), vec![None]);
        assert_eq!(desired_targets(MonitorMode::All, vec![1, 2], &[None]), vec![Some(1), Some(2)]);
    }

    #[test]
    fn temporary_empty_monitor_list_preserves_live_targets() {
        assert_eq!(desired_targets(MonitorMode::All, vec![], &[Some(1), Some(2)]), vec![Some(1), Some(2)]);
    }

    #[test]
    fn hotplug_and_reordering_keep_the_existing_monitor_identity() {
        let original = vec![Some(1), Some(2)];
        let reordered = desired_targets(MonitorMode::All, vec![2, 1], &original);
        assert!(reordered.iter().all(|target| original.contains(target)));
        let changed = desired_targets(MonitorMode::All, vec![2, 3], &original);
        assert_eq!(changed, vec![Some(2), Some(3)]);
        assert!(changed.contains(&Some(2)));
        assert!(!changed.contains(&Some(1)));
    }

    #[test]
    fn failed_first_monitor_does_not_prevent_later_monitors_opening() {
        let mut screens: Vec<(i32, &str)> = Vec::new();
        let mut failures = Vec::new();
        let mut attempts = Vec::new();
        let changed = reconcile_screens(
            &mut screens, &[1, 2, 3], |screen| &screen.0,
            |target| {
                attempts.push(*target);
                if *target == 1 { Err("cannot open 1".into()) }
                else { Ok((*target, "new")) }
            },
            |error| failures.push(error.to_owned()),
        ).unwrap();
        assert!(changed);
        assert_eq!(attempts, vec![1, 2, 3]);
        assert_eq!(screens, vec![(2, "new"), (3, "new")]);
        assert_eq!(failures, vec!["cannot open 1"]);
    }

    #[test]
    fn failed_hotplug_retains_live_state_and_is_retried() {
        let mut screens = vec![(1, "existing state")];
        let mut failures = Vec::new();
        let changed = reconcile_screens(
            &mut screens, &[1, 2], |screen| &screen.0,
            |target| Err(format!("cannot open {target}")),
            |error| failures.push(error.to_owned()),
        ).unwrap();
        assert!(!changed);
        assert_eq!(screens, vec![(1, "existing state")]);
        assert_eq!(failures, vec!["cannot open 2"]);

        let mut attempts = Vec::new();
        let changed = reconcile_screens(
            &mut screens, &[2, 1], |screen| &screen.0,
            |target| {
                attempts.push(*target);
                Ok((*target, "recovered"))
            },
            |_| panic!("unexpected failure"),
        ).unwrap();
        assert!(changed);
        assert_eq!(attempts, vec![2]);
        assert_eq!(screens, vec![(1, "existing state"), (2, "recovered")]);
    }

    #[test]
    fn partial_failure_still_removes_disconnected_screens() {
        let mut screens = vec![(1, "disconnected"), (2, "working")];
        let changed = reconcile_screens(
            &mut screens, &[2, 3], |screen| &screen.0,
            |_| Err("cannot open 3".into()),
            |_| {},
        ).unwrap();
        assert!(changed);
        assert_eq!(screens, vec![(2, "working")]);
    }

    #[test]
    fn all_failed_on_startup_reports_each_failure_and_exits() {
        let mut screens: Vec<i32> = Vec::new();
        let mut failures = Vec::new();
        let error = reconcile_screens(
            &mut screens, &[1, 2], |screen| screen,
            |target| Err(format!("cannot open {target}")),
            |error| failures.push(error.to_owned()),
        ).unwrap_err();
        assert!(screens.is_empty());
        assert_eq!(failures, vec!["cannot open 1", "cannot open 2"]);
        assert!(error.contains("no fullscreen windows remain"));
        assert!(error.contains("cannot open 1"));
        assert!(error.contains("cannot open 2"));
    }

    #[test]
    fn last_live_screen_disconnected_and_replacement_fails() {
        let mut screens = vec![1];
        let error = reconcile_screens(
            &mut screens, &[2], |screen| screen,
            |_| Err("cannot open 2".into()),
            |_| {},
        ).unwrap_err();
        assert!(screens.is_empty());
        assert!(error.contains("cannot open 2"));
    }

    #[test]
    fn active_mode_single_window_failure_is_fatal() {
        let mut screens: Vec<Option<i32>> = Vec::new();
        let error = reconcile_screens(
            &mut screens, &[None], |screen| screen,
            |_| Err("cannot open compositor-selected monitor".into()),
            |_| {},
        ).unwrap_err();
        assert!(screens.is_empty());
        assert!(error.contains("cannot open compositor-selected monitor"));
    }

    #[test]
    fn independent_nonzero_screen_seeds_preserve_first_screen() {
        assert_eq!(screen_seed(0), BASE_SEED);
        let seeds: std::collections::HashSet<_> = (0..64).map(screen_seed).collect();
        assert_eq!(seeds.len(), 64);
        assert!(!seeds.contains(&0));
    }

    #[test]
    fn screens_share_immutable_assets_but_not_animation_state_or_dimensions() {
        // No real monitor or installed font required for this regression test.
        let assets = RenderAssets {
            layers: vec![Layer {
                glyphs: Rc::new(vec![GlyphBmp { w: 1, h: 1, left: 0, top: 0, cov: vec![255] }]),
                cell_w: 10,
                cell_h: 10,
                cols: 0,
                rows: 0,
                columns: Vec::new(),
                speed_scale: 1.0,
                brightness: 1.0,
            }],
            mask: Some(Rc::new(MaskData { lum: vec![1.0], w: 1, h: 1 })),
        };
        let config = Config::default();
        let mut first = App::from_assets(&config, &assets, screen_seed(0));
        let mut second = App::from_assets(&config, &assets, screen_seed(1));
        assert!(Rc::ptr_eq(&first.layers[0].glyphs, &second.layers[0].glyphs));
        assert!(Rc::ptr_eq(first.mask.as_ref().unwrap(), second.mask.as_ref().unwrap()));
        assert_ne!(first.rng.0, second.rng.0);

        first.rebuild_grid(1920, 1080);
        second.rebuild_grid(1080, 1920);
        assert_eq!((first.layers[0].cols, first.layers[0].rows), (192, 108));
        assert_eq!((second.layers[0].cols, second.layers[0].rows), (108, 192));
        assert_eq!(first.ghost_weights.len(), 192 * 108);
        assert_eq!(second.ghost_weights.len(), 108 * 192);

        let second_head = second.layers[0].columns[0].head;
        first.step(0.05);
        assert_eq!(second.layers[0].columns[0].head, second_head);
        first.rebuild_grid(800, 600);
        assert_eq!(first.grid_size, (800, 600));
        assert_eq!(second.grid_size, (1080, 1920));
    }
}
