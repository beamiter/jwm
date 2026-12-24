//! Keep the effect's worker commands and status identical on both hosts.
macro_rules! delegate_waterlily_controls {
    () => {
        fn compositor_toggle_waterlily_effect(&mut self) -> Option<bool> {
            self.compositor
                .as_mut()
                .map(|compositor| compositor.waterlily.toggle_waterlily_effect())
        }

        fn compositor_set_waterlily_case(&mut self, case: &str) -> Option<bool> {
            self.compositor
                .as_mut()
                .map(|compositor| compositor.waterlily.set_waterlily_case(case))
        }

        fn compositor_set_waterlily_palette(&mut self, palette: &str) -> Option<bool> {
            self.compositor
                .as_mut()
                .map(|compositor| compositor.waterlily.set_waterlily_palette(palette))
        }

        fn compositor_waterlily_status(&self) -> Option<crate::backend::api::WaterlilyStatus> {
            self.compositor
                .as_ref()
                .map(|compositor| compositor.waterlily.waterlily_status())
        }
    };
}
pub(crate) use delegate_waterlily_controls;
