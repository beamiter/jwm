use gtk::prelude::*;
use jwm_video::Engine;
use std::{path::Path, process::Command};

pub fn fixture(path: &Path, color: &str) {
    assert!(
        Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                &format!("color=c={color}:size=160x90:rate=30"),
                "-t",
                "1.2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p"
            ])
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
}
pub fn pixel(engine: &Engine, window: &gtk::Window) -> Option<[u8; 3]> {
    let paintable = engine.paintable()?;
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, 160., 90.);
    let node = snapshot.to_node()?;
    let texture = window.renderer()?.render_texture(&node, None);
    let mut bytes = vec![0; texture.width() as usize * texture.height() as usize * 4];
    texture.download(&mut bytes, texture.width() as usize * 4);
    let i = (texture.height() as usize / 2 * texture.width() as usize
        + texture.width() as usize / 2)
        * 4;
    Some([bytes[i + 2], bytes[i + 1], bytes[i]])
}
