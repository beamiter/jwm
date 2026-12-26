//! Mouse-only exploration of the live catalogue. The override belongs to the
//! compositor so it cannot change the picker, saved per-tag scenes or config.
use super::super::{
    celestial_layout::CelestialCanvas, sky_catalog::FIELDS, wallpaper::SCENE_CHOICES,
};
use super::CelestialWallpapers;
use crate::config::{
    AstronomyOutputConfig, BehaviorConfig, CONFIG, Config, astronomy::set_output_scene,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) const FIELD_APPROACH: Duration = Duration::from_millis(1400);

pub(super) struct Tour {
    saved: Arc<Config>,
    pub(super) view: BehaviorConfig,
    pub(super) connector: String,
    pub(super) titles_hidden: bool,
    next_step: Option<Instant>,
}

impl Tour {
    pub(super) fn matches(&self, behavior: &BehaviorConfig) -> bool {
        std::ptr::eq(self.saved.behavior(), behavior)
    }

    fn select(&mut self, scene: &str, plan: &[CelestialCanvas]) {
        let view = &mut self.view;
        if view.wallpaper_effect == "solar-system" {
            view.wallpaper_effect = "astronomy".into();
            view.wallpaper_astronomy_layout = "span".into();
        }
        // The two legacy layouts derive their scenes from output order. Keep
        // every other output on its resolved scene for the entire tour.
        if matches!(
            view.wallpaper_astronomy_layout.as_str(),
            "per-output" | "earth-moon"
        ) {
            view.wallpaper_astronomy_layout = "independent".into();
            view.wallpaper_astronomy_outputs = plan
                .iter()
                .map(|c| {
                    (
                        c.connector.clone(),
                        AstronomyOutputConfig::independent(&c.scene),
                    )
                })
                .collect();
        }
        if view.wallpaper_astronomy_layout == "independent" && !self.connector.is_empty() {
            set_output_scene(
                &mut view.wallpaper_astronomy_outputs,
                &self.connector,
                scene,
            );
        } else {
            view.wallpaper_astronomy_scene = scene.into();
        }
    }

    pub(super) fn motion_enabled(&self) -> bool {
        self.saved.motion_enabled()
    }

    pub(super) fn field_revealed(&mut self, now: Instant) {
        self.next_step = Some(now + FIELD_APPROACH);
    }

    pub(super) fn fade_duration(&self) -> Duration {
        if self.saved.motion_enabled() && self.view.wallpaper_crossfade {
            Duration::from_millis(self.view.wallpaper_crossfade_duration_ms.min(30_000))
        } else {
            Duration::ZERO
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stop {
    scene: &'static str,
    field: Option<usize>,
}

impl Stop {
    // Use the actually displayed field, including changes made by picking a
    // locator or zooming back to the overview between wheel events.
    fn adjacent(scene: &str, focus: Option<u8>, forward: bool) -> Option<Self> {
        let n = SCENE_CHOICES.len();
        let count = n + FIELDS.len();
        let index = match (scene, focus) {
            ("galaxy", Some(field)) if (field as usize) < FIELDS.len() => n + field as usize,
            _ => SCENE_CHOICES.iter().position(|row| row.1 == scene)?,
        };
        let next = (index + if forward { 1 } else { count - 1 }) % count;
        Some(match SCENE_CHOICES.get(next) {
            Some(row) => Self {
                scene: row.1,
                field: None,
            },
            None => Self {
                scene: "galaxy",
                field: Some(next - n),
            },
        })
    }
}

impl CelestialWallpapers {
    pub(super) fn effective_behavior<'a>(
        &'a self,
        saved: &'a BehaviorConfig,
    ) -> &'a BehaviorConfig {
        self.tour
            .as_ref()
            .filter(|t| t.matches(saved))
            .map_or(saved, |t| &t.view)
    }

    fn tour_canvas(&self, point: [f64; 2]) -> Option<(&CelestialCanvas, Option<u8>)> {
        if self.astronomy_interaction_available()
            && let Some(canvas) = self.astronomy_wallpaper.tour_at(point)
        {
            return Some(canvas);
        }
        self.solar_system_interactive()
            .then(|| self.solar_system_wallpaper.tour_at(point))
            .flatten()
            .map(|c| (c, None))
    }

    pub(crate) fn touring(&self) -> bool {
        self.tour.is_some()
    }

    pub(super) fn end_tour(&mut self) {
        if self.tour.take().is_some() {
            self.astronomy_wallpaper.tour_destination(None);
            self.solar_system_wallpaper.stop_flights();
            self.transition.cancel();
            self.astronomy_wallpaper.cache.invalidate();
            self.title.suspend();
            self.needs_render = true;
        }
    }

    pub(crate) fn set_tour(&mut self, point: [f64; 2], active: bool) -> bool {
        if !active {
            self.end_tour();
            return true;
        }
        if !self.configured || self.touring() {
            return false;
        }
        let Some((canvas, _)) = self.tour_canvas(point) else {
            return false;
        };
        let saved = CONFIG.load_full();
        self.tour = Some(Box::new(Tour {
            view: saved.behavior().clone(),
            saved,
            connector: canvas.connector.clone(),
            titles_hidden: false,
            next_step: None,
        }));
        self.astronomy_wallpaper.cache.invalidate();
        self.needs_render = true;
        true
    }

    pub(crate) fn step_tour(&mut self, point: [f64; 2], forward: bool) -> bool {
        let now = Instant::now();
        let Some(tour) = self.tour.as_ref() else {
            return false;
        };
        if !tour.matches(CONFIG.load().behavior())
            || self.transition.active()
            || tour.next_step.is_some_and(|then| now < then)
        {
            return false;
        }
        let Some((canvas, focus)) = self.tour_canvas(point) else {
            return false;
        };
        if canvas.connector != tour.connector {
            return false;
        }
        let Some(stop) = Stop::adjacent(&canvas.scene, focus, forward) else {
            return false;
        };
        let overview = canvas.scene == "galaxy" && stop.scene == "galaxy" && stop.field.is_none();
        if overview {
            if !self.astronomy_reset(point[0], point[1]) {
                return false;
            }
        } else {
            let group = canvas.group_key.clone();
            let solar = canvas.scene == "solar-system";
            let duration = tour.fade_duration();
            self.start_transition(&group, solar, stop.scene == "solar-system", duration);
            let tour = self.tour.as_mut().unwrap();
            tour.select(stop.scene, self.astronomy_wallpaper.tour_plan());
            self.astronomy_wallpaper
                .tour_destination(stop.field.map(|i| (tour.connector.clone(), i)));
        }
        // A wheel burst is a single step. Leave time for the native approach
        // flight to finish before accepting another field.
        let tour = self.tour.as_mut().unwrap();
        let delay = if !tour.saved.motion_enabled() {
            Duration::from_millis(250)
        } else if overview {
            Duration::from_millis(900)
        } else if stop.field.is_some() {
            FIELD_APPROACH
        } else {
            Duration::from_millis(420)
        };
        tour.next_step = Some(now + delay);
        self.needs_render = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{
        celestial_layout::resolve_celestial_canvases, deep_sky::DEEP_SKY_TARGETS,
    };
    use super::*;

    #[test]
    fn tour_round_trip_includes_every_scene_and_observed_field_once() {
        assert_eq!(FIELDS.len(), DEEP_SKY_TARGETS.len());
        let mut stops = SCENE_CHOICES
            .iter()
            .map(|row| Stop {
                scene: row.1,
                field: None,
            })
            .collect::<Vec<_>>();
        stops.extend((0..FIELDS.len()).map(|i| Stop {
            scene: "galaxy",
            field: Some(i),
        }));
        for (i, stop) in stops.iter().enumerate() {
            for forward in [true, false] {
                let j = if forward { i + 1 } else { i + stops.len() - 1 };
                assert_eq!(
                    Stop::adjacent(stop.scene, stop.field.map(|i| i as u8), forward),
                    Some(stops[j % stops.len()])
                );
            }
        }
        assert_eq!(Stop::adjacent("absent", None, true), None);
    }

    #[test]
    fn tour_preserves_other_outputs_and_does_not_write_the_saved_config() {
        let saved = CONFIG.load_full();
        let original = saved.behavior().wallpaper_astronomy_outputs.clone();
        let mut tour = Tour {
            view: saved.behavior().clone(),
            saved: saved.clone(),
            connector: "B".into(),
            titles_hidden: false,
            next_step: None,
        };
        let outputs = [("A".into(), 0, 0, 800, 600), ("B".into(), 800, 0, 800, 600)];
        tour.view.wallpaper_effect = "astronomy".into();
        tour.view.wallpaper_astronomy_layout = "earth-moon".into();
        let plan = resolve_celestial_canvases((1600, 600), &outputs, &tour.view);
        tour.select("saturn", &plan);
        let after = resolve_celestial_canvases((1600, 600), &outputs, &tour.view);
        assert_eq!(after[0].scene, plan[0].scene);
        assert_eq!(after[1].scene, "saturn");
        for output in tour.view.wallpaper_astronomy_outputs.values_mut() {
            output.group = "pair".into();
        }
        tour.select("galaxy", &after);
        assert!(
            tour.view
                .wallpaper_astronomy_outputs
                .values()
                .all(|o| o.scene == "galaxy")
        );
        assert_eq!(saved.behavior().wallpaper_astronomy_outputs, original);
        assert!(tour.matches(saved.behavior()));
        assert!(!tour.matches(&tour.view));
    }
}
