"""Extract exact candidate helper+pure unit test for the standalone Rust benchmark."""
import pathlib
import sys
s=pathlib.Path(sys.argv[1]).read_text()
h=s[s.index('fn preview_pixels('):s.index('pub fn run_worker(')]
t=s[s.index('    #[test]\n    fn preview_pixels_borrow'):s.index('    #[test]\n    fn mapped_preview_plane')]
pathlib.Path(__file__).with_name('helper.rs').write_text(
    'const WIDTH: u32 = 160;\nconst HEIGHT: u32 = 90;\nconst BYTES: usize = 160 * 90 * 4;\n'+h+t)
