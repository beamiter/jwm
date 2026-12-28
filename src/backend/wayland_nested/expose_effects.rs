//! Both windowed hosts use one grid for Exposé and Ctrl+Alt+Tab.
//! Neither mode implies support for unrelated desktop effects.
macro_rules! expose_effects {
    () => {
        fn compositor_set_overview_mode(
            &mut self,
            active: bool,
            windows: &[(WindowId, f32, f32, f32, f32, bool, String)],
        ) {
            if active {
                if !self.scene.expose.window_overview() {
                    nested::set_expose(self.state.get_mut(), &self.shared, true);
                }
                let size = self.compositor_expose_size().unwrap_or((1, 1));
                self.scene.expose.set_window_overview(
                    windows,
                    &self.state.borrow().window_geometry,
                    [size.0 as f32, size.1 as f32],
                );
            } else if self.scene.expose.window_overview() {
                nested::set_expose(self.state.get_mut(), &self.shared, false);
                self.scene.expose = Default::default();
            } else {
                return;
            }
            self.request_render();
        }

        fn compositor_set_overview_selection(&mut self, window: WindowId) {
            if self.scene.expose.window_overview() && self.scene.expose.select(Some(window)) {
                self.request_render();
            }
        }

        fn compositor_set_expose_search(
            &mut self,
            search: Option<crate::backend::api::ExposeSearch>,
        ) {
            if self.scene.expose.set_search(search) {
                self.request_render();
            }
        }

        fn compositor_set_expose_shelf(
            &mut self,
            shelf: Option<std::sync::Arc<crate::backend::compositor_common::expose::shelf::Shelf>>,
        ) {
            self.scene.expose.shelf = shelf;
        }

        fn compositor_set_expose_transfer(
            &mut self,
            cue: Option<crate::backend::compositor_common::expose::TransferCue>,
        ) {
            if self.scene.expose.transfer(cue) {
                self.request_render();
            }
        }

        fn compositor_set_expose_mode(
            &mut self,
            active: bool,
            windows: Vec<(WindowId, i32, i32, u32, u32, String)>,
        ) {
            if self.scene.expose.window_overview() {
                return;
            }
            if self.scene.expose.active() != active {
                nested::set_expose(self.state.get_mut(), &self.shared, active);
            }
            let size = self.compositor_expose_size().unwrap_or((1, 1));
            self.scene
                .expose
                .set(active, windows, [size.0 as f32, size.1 as f32]);
            self.request_render();
        }

        fn compositor_expose_size(&self) -> Option<(u32, u32)> {
            self.output
                .current_mode()
                .map(|m| (m.size.w.max(1) as u32, m.size.h.max(1) as u32))
        }

        fn compositor_expose_click(&mut self, x: f32, y: f32) -> Option<WindowId> {
            self.scene.expose.hit(x, y)
        }

        fn compositor_expose_selected(&mut self) -> Option<WindowId> {
            self.scene.expose.selected()
        }

        fn compositor_expose_move(&mut self, dir: crate::backend::api::ExposeNavDirection) {
            if self.scene.expose.step(dir) {
                self.request_render();
            }
        }

        fn compositor_expose_select(&mut self, win: Option<WindowId>) {
            if self.scene.expose.select(win) {
                self.request_render();
            }
        }
    };
}

pub(crate) use expose_effects;
