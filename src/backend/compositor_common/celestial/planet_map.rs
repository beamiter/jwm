//! Optional mapped planets shared by the globe and perspective renderers.
use super::astronomy_materials::{decode_map_with_source_size, terrain_grid};
use super::{gl_material, procedural_wallpaper_cache, wallpaper};
use crate::backend::compositor_common::animated_wallpaper::{
    CelestialBody, resolve_planet_texture,
};
use glow::HasContext;
use std::sync::{Arc, OnceLock};

pub(super) struct PlanetLoad {
    colour: wallpaper::DeferredWallpaperLoad,
    // The existing bounded worker returns RGBA. Publish the optional companion
    // before completing that same job, so neither half can outlive cancellation.
    terrain: Option<Arc<OnceLock<image::GrayImage>>>,
}

#[derive(Default)]
pub(super) struct PlanetMap {
    pub(super) pending: Option<PlanetLoad>,
    pub(super) texture: Option<glow::Texture>,
    pub(super) elevation: Option<glow::Texture>,
}

fn mars_grid(path: &std::path::Path, size: (u32, u32), limit: u32) -> Option<image::GrayImage> {
    if !path.ends_with("mars-nasa-viking.jpg") || size != (1440, 720) || limit < 2 {
        return None;
    }
    let grid = terrain_grid(path, "mars-nasa-mola.png", (5760, 2880))?;
    if grid.width() <= limit {
        return Some(grid);
    }
    // Fit smaller GPUs on the worker. Use an area average of actual samples.
    let width = limit & !1;
    Some(image::imageops::thumbnail(&grid, width, width / 2))
}

impl PlanetMap {
    pub(super) fn request(body: CelestialBody, limit: u32) -> Self {
        let pending = resolve_planet_texture(body).map(|path| {
            let terrain = (body == CelestialBody::Mars).then(|| Arc::new(OnceLock::new()));
            let output = terrain.clone();
            let colour = wallpaper::DeferredWallpaperLoad::new(move |cancelled| {
                let (map, size) =
                    decode_map_with_source_size(&path, limit.min(4096), 8192, cancelled)?;
                if let Some(output) = output
                    && !cancelled.load(std::sync::atomic::Ordering::Acquire)
                    && let Some(grid) = mars_grid(path.as_ref(), size, limit)
                {
                    let _ = output.set(grid);
                }
                Some(map)
            });
            PlanetLoad { colour, terrain }
        });
        Self {
            pending,
            ..Self::default()
        }
    }

    /// Adopt only on a full material frame. An unsupported height texture
    /// leaves the colour image intact. No per-frame polling after adoption.
    pub(super) fn poll(&mut self, gl: &glow::Context) -> bool {
        let Some(load) = self.pending.as_ref() else {
            return false;
        };
        let data = match load.colour.try_recv() {
            Ok(data) => data,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                return false;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
        };
        let grid = self.pending.take().and_then(|load| load.terrain);
        debug_assert!(self.texture.is_none() && self.elevation.is_none());
        unsafe { gl.active_texture(glow::TEXTURE0) };
        let Some((colour, ..)) = gl_material::upload_wallpaper_texture(gl, &data) else {
            return false;
        };
        unsafe { procedural_wallpaper_cache::prepare_equirectangular_texture(gl, colour) };
        self.texture = Some(colour);
        if let Some(grid) = grid.as_ref().and_then(|grid| grid.get())
            && let Some(texture) = gl_material::upload_height_texture(gl, grid)
        {
            unsafe { procedural_wallpaper_cache::prepare_equirectangular_texture(gl, texture) };
            self.elevation = Some(texture);
        }
        true
    }

    pub(super) fn textures(&self) -> impl Iterator<Item = glow::Texture> + use<> {
        [self.texture, self.elevation].into_iter().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn mola_is_registered_north_up_and_east_positive_even_on_small_gpus() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/astronomy/mars-nasa-viking.jpg");
        for (limit, width) in [(8192, 5760), (2049, 2048)] {
            let grid = mars_grid(&path, (1440, 720), limit).unwrap();
            assert_eq!(grid.dimensions(), (width, width / 2));
            let height = |lon: f64, lat: f64| {
                let x = ((lon + 180.) * width as f64 / 360.) as u32;
                let y = ((90. - lat) * width as f64 / 360.) as u32;
                (i32::from(grid.get_pixel(x, y)[0]) - 72) * 120
            };
            // Opposite hemispheres and signs. A mirrored map or the source
            // file's unshifted longitude origin must fail both checks.
            assert!(height(-133., 18.) > 17000);
            assert!(height(67., -42.) < -5000);
            assert!(!grid.as_raw().contains(&255));
        }
        assert!(mars_grid(&path, (1024, 512), 4096).is_none());
        assert!(mars_grid(&path, (1441, 720), 4096).is_none());
    }

    #[test]
    fn missing_or_damaged_mars_siblings_do_not_supply_height() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mars-nasa-viking.jpg");
        let colour = (1440, 720);
        assert!(mars_grid(&path, colour, 8192).is_none());
        let sibling = dir.path().join("mars-nasa-mola.png");
        image::GrayImage::new(8, 4).save(&sibling).unwrap();
        assert!(mars_grid(&path, colour, 8192).is_none());
        std::fs::write(&sibling, b"broken").unwrap();
        assert!(mars_grid(&path, colour, 8192).is_none());
    }
}
