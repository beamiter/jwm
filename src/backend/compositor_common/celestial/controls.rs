//! The two compositors own effect visibility and expose identical input
//! operations to the desktop. Always deliver cancellation, even mid-transition.
macro_rules! delegate_celestial_controls {
    () => {
        fn compositor_celestial_tour(&mut self, x: f64, y: f64, active: bool) -> bool {
            self.compositor.as_mut().is_some_and(|c| {
                (!active || c.celestial_input_ready()) && c.celestial.set_tour([x, y], active)
            })
        }

        fn compositor_celestial_touring(&self) -> bool {
            self.compositor
                .as_ref()
                .is_some_and(|c| c.celestial.touring())
        }

        fn compositor_celestial_step(&mut self, x: f64, y: f64, forward: bool) -> bool {
            self.compositor.as_mut().is_some_and(|c| {
                c.celestial_input_ready() && c.celestial.step_tour([x, y], forward)
            })
        }

        fn compositor_astronomy_begin_drag(&mut self, root_x: f64, root_y: f64) -> bool {
            self.compositor.as_mut().is_some_and(|c| {
                c.celestial_input_ready() && c.celestial.astronomy_begin_drag(root_x, root_y)
            })
        }

        fn compositor_astronomy_abort_drag(&mut self) {
            if let Some(compositor) = self.compositor.as_mut() {
                compositor.celestial.astronomy_abort_drag();
            }
        }

        fn compositor_astronomy_drag_motion(&mut self, root_x: f64, root_y: f64) -> bool {
            self.compositor.as_mut().is_some_and(|c| {
                c.celestial_input_ready() && c.celestial.astronomy_drag_motion(root_x, root_y)
            })
        }

        fn compositor_astronomy_drag_active(&self) -> bool {
            self.compositor
                .as_ref()
                .is_some_and(|c| c.celestial_input_ready() && c.celestial.astronomy_drag_active())
        }

        fn compositor_astronomy_end_drag(&mut self, end: $crate::backend::api::AstronomyDragEnd) {
            if let Some(compositor) = self.compositor.as_mut() {
                let end = if compositor.celestial_input_ready() {
                    end
                } else {
                    $crate::backend::api::AstronomyDragEnd::Cancel
                };
                compositor.celestial.astronomy_end_drag(end);
            }
        }

        fn compositor_astronomy_zoom(&mut self, root_x: f64, root_y: f64, steps: f64) -> bool {
            self.compositor.as_mut().is_some_and(|c| {
                c.celestial_input_ready() && c.celestial.astronomy_zoom(root_x, root_y, steps)
            })
        }

        fn compositor_astronomy_locate(&mut self, connector: Option<&str>, choice: &str) {
            if let Some(compositor) = self.compositor.as_mut() {
                compositor.celestial.astronomy_locate(connector, choice);
            }
        }

        fn compositor_astronomy_reset(&mut self, root_x: f64, root_y: f64) -> bool {
            self.compositor.as_mut().is_some_and(|c| {
                c.celestial_input_ready() && c.celestial.astronomy_reset(root_x, root_y)
            })
        }

        fn compositor_solar_system_interactive(&self) -> bool {
            self.compositor.as_ref().is_some_and(|c| {
                c.celestial_input_ready() && c.celestial.solar_system_interactive()
            })
        }

        fn compositor_solar_system_begin_drag(&mut self, root_x: f64, root_y: f64) -> bool {
            self.compositor.as_mut().is_some_and(|c| {
                c.celestial_input_ready() && c.celestial.solar_system_begin_drag(root_x, root_y)
            })
        }

        fn compositor_solar_system_abort_drag(&mut self) {
            if let Some(compositor) = self.compositor.as_mut() {
                compositor.celestial.solar_system_abort_drag();
            }
        }

        fn compositor_solar_system_drag_motion(&mut self, root_x: f64, root_y: f64) -> bool {
            self.compositor.as_mut().is_some_and(|c| {
                c.celestial_input_ready() && c.celestial.solar_system_drag_motion(root_x, root_y)
            })
        }

        fn compositor_solar_system_drag_active(&self) -> bool {
            self.compositor.as_ref().is_some_and(|c| {
                c.celestial_input_ready() && c.celestial.solar_system_drag_active()
            })
        }

        fn compositor_solar_system_end_drag(&mut self, activate_click: bool) {
            if let Some(compositor) = self.compositor.as_mut() {
                let activate_click = activate_click && compositor.celestial_input_ready();
                compositor.celestial.solar_system_end_drag(activate_click);
            }
        }

        fn compositor_solar_system_zoom(&mut self, root_x: f64, root_y: f64, steps: f64) -> bool {
            self.compositor.as_mut().is_some_and(|c| {
                c.celestial_input_ready() && c.celestial.solar_system_zoom(root_x, root_y, steps)
            })
        }

        fn compositor_solar_system_leave_closeup(&mut self, root_x: f64, root_y: f64) -> bool {
            self.compositor.as_mut().is_some_and(|c| {
                c.celestial_input_ready() && c.celestial.solar_system_leave_closeup(root_x, root_y)
            })
        }

        fn compositor_solar_system_camera_delta(
            &mut self,
            azimuth: f32,
            elevation: f32,
            zoom_steps: f32,
        ) -> bool {
            self.compositor.as_mut().is_some_and(|c| {
                c.celestial_input_ready()
                    && c.celestial
                        .solar_system_camera_delta(azimuth, elevation, zoom_steps)
            })
        }

        fn compositor_celestial_status(
            &self,
        ) -> Option<$crate::backend::api::CelestialStatusSnapshot> {
            self.compositor
                .as_ref()
                .map(|c| c.celestial.status_snapshot())
        }
    };
}
pub(crate) use delegate_celestial_controls;
