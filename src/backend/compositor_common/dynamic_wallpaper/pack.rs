use super::{heif, is_heif};
use base64::prelude::*;
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

fn hour(path: &Path) -> Option<usize> {
    path.file_stem()?
        .to_str()?
        .split(['_', ' '])
        .find_map(|token| {
            let (hour, minute) = token.split_once(['-', ':'])?;
            let value = hour.parse().ok()?;
            (hour.len() == 2 && minute == "00" && value < 24).then_some(value)
        })
}

fn hourly_frames(folder: &Path) -> io::Result<Vec<PathBuf>> {
    let mut timed = [const { None }; 24];
    // Retain at most 25 unlabelled paths to distinguish exactly 24 from overflow.
    let mut untimed = Vec::new();
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if !crate::jwm::features::wallpaper::is_image(&path) || is_heif(&path) || !path.is_file() {
            continue;
        }
        if let Some(hour) = hour(&path) {
            if timed[hour].replace(path).is_some() {
                return Err(io::Error::other(format!("two images match {hour:02}:00")));
            }
        } else if untimed.len() <= 24 {
            untimed.push(path);
        }
    }
    if timed.iter().all(Option::is_none) && untimed.len() == 24 {
        untimed.sort();
        return Ok(untimed);
    }
    timed.into_iter()
        .enumerate()
        .map(|(hour, path)| {
            path.ok_or_else(|| io::Error::other(format!(
                "missing frame for {hour:02}:00. Use HH-00 filenames or supply exactly 24 images in filename order"
            )))
        })
        .collect()
}

fn hourly_xmp() -> io::Result<String> {
    let frames: Vec<_> = (0..24)
        .map(|i| serde_json::json!({"i": i, "t": f64::from(i) / 24.0}))
        .collect();
    let schedule = serde_json::json!({"ti": frames, "ap": {"l": 12, "d": 0}});
    let mut plist = Vec::new();
    plist::to_writer_binary(&mut plist, &schedule).map_err(io::Error::other)?;
    Ok(format!(
        r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:apple_desktop="http://ns.apple.com/namespace/1.0/" apple_desktop:h24="{}"/></rdf:RDF></x:xmpmeta>"#,
        BASE64_STANDARD.encode(plist)
    ))
}

/// Create a portable h24 HEIC and publish the completed file into the picker
/// library (or the requested destination) without replacing an existing file.
pub fn pack_hourly_folder(folder: &Path, output: Option<&Path>) -> io::Result<PathBuf> {
    let folder = folder.canonicalize()?;
    let paths = hourly_frames(&folder)?;
    let output = if let Some(output) = output {
        output.to_owned()
    } else {
        let mut name = folder
            .file_name()
            .ok_or_else(|| io::Error::other("missing folder name"))?
            .to_owned();
        name.push(".heic");
        crate::jwm::features::wallpaper::bundled_wallpaper_directory(
            &dirs::home_dir().ok_or_else(|| io::Error::other("no home directory"))?,
            env::var_os("XDG_CONFIG_HOME").as_deref(),
        )
        .join(name)
    };
    if !is_heif(&output) {
        return Err(io::Error::other("output must end in .heic or .heif"));
    }
    if output.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", output.display()),
        ));
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let temp = tempfile::NamedTempFile::new_in(parent)?;
    heif::encode(&paths, hourly_xmp()?.as_bytes(), temp.path())?;
    if temp.as_file().metadata()?.len() > super::MAX_BUNDLE_BYTES {
        return Err(io::Error::other(
            "wallpaper exceeds the HEIC bundle size limit",
        ));
    }
    temp.persist_noclobber(&output)?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::compositor_common::dynamic_wallpaper::Schedule;

    #[test]
    fn hourly_filenames_win_over_cover_and_input_order() {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path();
        fs::write(dir.join("00_base_wallpaper.jpg"), []).unwrap();
        for h in (0..24).rev() {
            fs::write(dir.join(format!("{:02}_{h:02}-00_example.jpg", h + 1)), []).unwrap();
        }
        let paths = hourly_frames(dir).unwrap();
        assert_eq!(paths.len(), 24);
        for (index, path) in paths.iter().enumerate() {
            assert_eq!(hour(path), Some(index));
        }
        fs::write(dir.join("00-00.jpg"), []).unwrap();
        assert!(hourly_frames(dir).is_err());
        fs::remove_file(dir.join("00-00.jpg")).unwrap();
        fs::remove_file(&paths[13]).unwrap();
        assert!(
            hourly_frames(dir)
                .unwrap_err()
                .to_string()
                .contains("13:00")
        );
    }

    #[test]
    fn h24_roundtrips_at_every_boundary_in_both_clock_directions() {
        let xml = hourly_xmp().unwrap();
        let schedule = Schedule::from_xmp(xml.as_bytes(), 24).unwrap().unwrap();
        for h in (0..24).rev() {
            assert_eq!(schedule.frame(h * 3600), Some(h as usize));
            assert_eq!(schedule.frame(h * 3600 + 3599), Some(h as usize));
        }
        assert!(Schedule::from_xmp(xml.as_bytes(), 23).is_err());
        let late_start = Schedule(vec![(3600, 1), (23 * 3600, 0)]);
        assert_eq!(late_start.frame(0), Some(0));
        assert_eq!(late_start.frame(3600), Some(1));
    }

    #[test]
    #[ignore = "requires libheif with an HEVC encoder and decoder"]
    fn native_heic_pack_decodes_the_scheduled_pixels() {
        let folder = tempfile::tempdir().unwrap();
        for h in 0..24 {
            image::RgbImage::from_pixel(32, 32, image::Rgb([h * 10, 64, 128]))
                .save(folder.path().join(format!("{h:02}.png")))
                .unwrap();
        }
        let output = folder.path().join("day.heic");
        pack_hourly_folder(folder.path(), Some(&output)).unwrap();
        let bytes = fs::read(&output).unwrap();
        for h in 0..24 {
            let picture =
                heif::decode(&bytes, 128, 128, 4096, |table| table.frame(h * 3600)).unwrap();
            let pixel = picture.into_rgb8().get_pixel(16, 16)[0];
            assert!(pixel.abs_diff(h as u8 * 10) < 6, "hour {h}, red {pixel}");
        }
        assert!(pack_hourly_folder(folder.path(), Some(&output)).is_err());
        assert_eq!(fs::read(output).unwrap(), bytes);
    }
}
