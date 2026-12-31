use super::{ImageNotifier, worker};
use jwm_content_core::FileVersion;
use jwm_content_metadata::{ColorProfile, PhotoMetadata};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver},
    },
};

const MAX_REQUESTS: usize = 4;
static REQUESTS: AtomicUsize = AtomicUsize::new(0);

// A blocked filesystem can hold a parent thread before a child is started.
pub(super) struct ReadSlot;

impl ReadSlot {
    pub(super) fn acquire() -> Result<Self, String> {
        #[allow(
            deprecated,
            reason = "MSRV 1.92 predates AtomicUsize::try_update (1.95); preserve the bounded atomic update"
        )]
        let acquired = REQUESTS.fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
            (count < MAX_REQUESTS).then_some(count + 1)
        });
        acquired
            .map(|_| Self)
            .map_err(|_| "图片信息读取繁忙，请稍后重试。".into())
    }
}

impl Drop for ReadSlot {
    fn drop(&mut self) {
        REQUESTS.fetch_sub(1, Ordering::Release);
    }
}

pub(crate) struct ImageMetadataView {
    pub(super) generation: u64,
    pub(crate) title: String,
    pub(crate) details: String,
    display_size: (i32, i32),
    cancelled: Arc<AtomicBool>,
    receiver: Option<Receiver<Result<PhotoMetadata, String>>>,
}

impl ImageMetadataView {
    pub(super) fn start(
        path: PathBuf,
        version: FileVersion,
        generation: u64,
        display_size: (i32, i32),
        ready: ImageNotifier,
    ) -> Result<Self, String> {
        let slot = ReadSlot::acquire()?;
        let title = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .chars()
            .filter(|c| !c.is_control())
            .take(160)
            .collect();
        let (send, receiver) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        std::thread::Builder::new()
            .name("jwm-image-metadata".into())
            .spawn(move || {
                let _slot = slot;
                ready.publish(send, worker::metadata(&path, version, &worker_cancelled));
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            generation,
            title,
            details: "正在读取图片信息…".into(),
            display_size,
            cancelled,
            receiver: Some(receiver),
        })
    }

    pub(crate) fn loading(&self) -> bool {
        self.receiver.is_some()
    }

    pub(crate) fn poll(&mut self) -> bool {
        let Some(receive) = &self.receiver else {
            return false;
        };
        let result = match receive.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Err("图片信息读取已中断。".into()),
        };
        self.receiver = None;
        self.details = match result {
            Ok(info) => format_details(info, self.display_size),
            Err(error) => error,
        };
        true
    }
}

impl Drop for ImageMetadataView {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

fn format_details(info: PhotoMetadata, display_size: (i32, i32)) -> String {
    let (width, height) = info
        .dimensions
        .unwrap_or((display_size.0 as u32, display_size.1 as u32));
    let format = info.format.unwrap_or_else(|| "图片".into());
    let mut lines = vec![format!(
        "{} · {width} × {height} 像素",
        format.to_uppercase()
    )];
    if let Some(camera) = info.camera {
        lines.push(format!("相机　{camera}"));
    }
    if let Some(lens) = info.lens {
        lines.push(format!("镜头　{lens}"));
    }
    if let Some(time) = info.captured_at {
        lines.push(format!("拍摄时间　{time}"));
    }
    if let Some(orientation) = info.orientation {
        lines.push(format!("EXIF 方向　{orientation}"));
    }
    if let Some((latitude, longitude)) = info.location {
        lines.push(format!("GPS　{latitude:.6}, {longitude:.6}"));
    }
    lines.push(match info.color_profile {
        ColorProfile::Embedded { color_space, bytes } => {
            format!("ICC　{color_space} · {bytes} B")
        }
        ColorProfile::Absent => "ICC　未嵌入配置文件".into(),
        ColorProfile::Invalid => "ICC　配置文件标头无效".into(),
        ColorProfile::Unavailable => "ICC　无法读取".into(),
    });
    if info.scan_limited {
        lines.push("元数据读取范围为文件开头的 8 MiB。".into());
    }
    lines.join("\n")
}
