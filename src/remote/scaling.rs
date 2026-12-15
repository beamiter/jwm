//! Where frames are shrunk or enlarged: auto, gpu or cpu.

use std::ffi::OsString;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::rust_connection::RustConnection;

/// Where frames are scaled to the target dimensions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScalingPolicy {
    /// Use XRender downscaling/upscaling, except on NVIDIA's proprietary driver
    /// where operations on composited or offscreen pixmaps can return unfinished frames.
    #[default]
    Auto,
    /// Always use XRender scaling in the X server.
    Gpu,
    /// Force CPU scaling and the host's core X11 readback.
    Cpu,
}

impl ScalingPolicy {
    /// Explicit compatibility mode also forces the host's core GetImage.
    /// NVIDIA Auto can use MIT-SHM to read its private snapshot pixmap.
    #[must_use]
    pub(crate) fn requires_core_readback(self) -> bool {
        self == Self::Cpu
    }

    #[must_use]
    pub fn allows_gpu(self, nvidia_driver: bool) -> bool {
        match self {
            Self::Gpu => true,
            Self::Cpu => false,
            Self::Auto => !nvidia_driver,
        }
    }
}

/// Whether to apply the NVIDIA X11 readback and scaling workarounds.
///
/// Extensions are server-wide. A PRIME offload GPU can register both of
/// these even when Intel drives the desktop. Only relax the workaround
/// when the server identifies the actual screen's DRM device.
#[must_use]
pub fn nvidia_driver(conn: &RustConnection) -> bool {
    let advertised = ["NV-GLX", "NV-CONTROL"]
        .iter()
        .any(|name| conn.extension_information(name).ok().flatten().is_some());
    needs_nvidia_workaround(advertised, || {
        // This API does not identify a root on multi-screen servers.
        let [screen] = conn.setup().roots.as_slice() else {
            return None;
        };
        screen_driver(conn, screen.root)
    })
}

fn needs_nvidia_workaround(advertised: bool, probe: impl FnOnce() -> Option<OsString>) -> bool {
    if !advertised {
        return false;
    }
    let driver = probe();
    match driver.as_deref().and_then(|name| name.to_str()) {
        Some(name @ ("i915" | "xe" | "amdgpu")) => {
            eprintln!(
                "jwm-remote: X11 DRI3 screen uses {name} despite NVIDIA extensions; using normal X11 scaling"
            );
            false
        }
        _ => true,
    }
}

#[cfg(target_os = "linux")]
fn screen_driver(conn: &RustConnection, root: u32) -> Option<OsString> {
    use std::fs::File;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use x11rb::protocol::dri3;

    // Provider zero asks for the device backing this drawable. Do not
    // guess from the first card in /dev/dri or enumerate secondary GPUs.
    const DRM_MAJOR: u32 = 226;
    let version = dri3::query_version(conn, 1, 0).ok()?.reply().ok()?;
    if version.major_version < 1 {
        return None;
    }
    let reply = dri3::open(conn, root, 0).ok()?.reply().ok()?;
    if reply.nfd != 1 {
        return None;
    }
    let device = File::from(reply.device_fd).metadata().ok()?;
    if !device.file_type().is_char_device() || libc::major(device.rdev()) != DRM_MAJOR {
        return None;
    }
    let minor = libc::minor(device.rdev());
    let driver =
        std::fs::read_link(format!("/sys/dev/char/{DRM_MAJOR}:{minor}/device/driver")).ok()?;
    driver.file_name().map(OsString::from)
}

#[cfg(not(target_os = "linux"))]
fn screen_driver(_: &RustConnection, _: u32) -> Option<OsString> {
    None
}

impl std::str::FromStr for ScalingPolicy {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "gpu" | "xrender" => Ok(Self::Gpu),
            "cpu" => Ok(Self::Cpu),
            _ => Err(format!(
                "invalid scaling policy {value:?}; choose auto, gpu or cpu"
            )),
        }
    }
}

impl std::fmt::Display for ScalingPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auto => write!(f, "auto"),
            Self::Gpu => write!(f, "gpu"),
            Self::Cpu => write!(f, "cpu"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offload_extensions_do_not_force_double_readback_on_a_known_mesa_screen() {
        assert!(!needs_nvidia_workaround(false, || panic!(
            "unexpected DRI3 probe"
        )));
        for driver in ["i915", "xe", "amdgpu"] {
            assert!(!needs_nvidia_workaround(true, || Some(driver.into())));
        }
        for driver in [None, Some("nvidia"), Some("nouveau"), Some("unknown")] {
            assert!(needs_nvidia_workaround(true, || driver.map(Into::into)));
        }
    }

    #[test]
    fn auto_scaling_avoids_xrender_only_on_the_nvidia_driver() {
        assert!(ScalingPolicy::Auto.allows_gpu(false));
        assert!(!ScalingPolicy::Auto.allows_gpu(true));
        // An explicit choice wins either way.
        assert!(ScalingPolicy::Gpu.allows_gpu(true));
        assert!(!ScalingPolicy::Cpu.allows_gpu(false));
        assert_eq!("XRender".parse(), Ok(ScalingPolicy::Gpu));
        assert_eq!("gpu".parse(), Ok(ScalingPolicy::Gpu));
        assert_eq!("cpu".parse(), Ok(ScalingPolicy::Cpu));
        assert_eq!("auto".parse(), Ok(ScalingPolicy::Auto));
        assert!("fast".parse::<ScalingPolicy>().is_err());
    }

    #[test]
    fn host_readback_compatibility_policy_matrix() {
        for (policy, nvidia, core) in [
            (ScalingPolicy::Cpu, false, true),
            (ScalingPolicy::Cpu, true, true),
            (ScalingPolicy::Auto, false, false),
            (ScalingPolicy::Auto, true, false),
            (ScalingPolicy::Gpu, false, false),
            (ScalingPolicy::Gpu, true, false),
        ] {
            assert_eq!(policy.requires_core_readback(), core);
            if core {
                assert!(!policy.allows_gpu(nvidia));
            }
        }
    }

    #[test]
    fn scaling_policy_formats_expected_string() {
        assert_eq!(ScalingPolicy::Auto.to_string(), "auto");
        assert_eq!(ScalingPolicy::Gpu.to_string(), "gpu");
        assert_eq!(ScalingPolicy::Cpu.to_string(), "cpu");
    }
}
