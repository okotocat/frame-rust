//! Present one video frame to several Plasma wallpaper views. The views scale
//! the shared picture to their own windows, so the crop must be identical.
use std::path::Path;
use std::sync::Arc;

use frame_desktop_host::DesktopHost;
use frame_video::{MpvLibrary, ShmTarget, VideoPlayer, VideoPlayerConfig, VideoScaleMode};

pub(super) struct Mirror {
    targets: Vec<ShmTarget>,
    size: (u32, u32),
}

fn shared_size(sizes: &[(u32, u32)]) -> Option<(u32, u32)> {
    let &(w, h) = sizes.first()?;
    if sizes.len() < 2
        || !sizes.iter().all(|&(x, y)| {
            x > 0 && y > 0 && u64::from(x) * u64::from(h) == u64::from(y) * u64::from(w)
        })
    {
        return None;
    }
    sizes.iter().copied().max()
}

impl Mirror {
    pub(super) fn plan(host: &DesktopHost, mode: VideoScaleMode) -> Option<Self> {
        let windows = host.windows();
        if mode == VideoScaleMode::Center || windows.len() < 2 {
            return None;
        }
        let targets = windows
            .iter()
            .map(|w| w.plasma_shm_target())
            .collect::<Option<Vec<_>>>()?;
        let sizes: Vec<_> = windows
            .iter()
            .map(|w| {
                let b = w.monitor().bounds;
                (b.width(), b.height())
            })
            .collect();
        Some(Self {
            targets,
            size: shared_size(&sizes)?,
        })
    }

    pub(super) fn start(
        self,
        host: &DesktopHost,
        lib: &Arc<MpvLibrary>,
        cfg: &VideoPlayerConfig,
        path: &Path,
    ) -> frame_video::Result<(String, VideoPlayer)> {
        let first = &host.windows()[0];
        let (width, height) = self.size;
        let config = VideoPlayerConfig {
            plasma_shm: self.targets,
            ..cfg.clone()
        };
        let player = VideoPlayer::attach_to_window(lib, first, width, height, config)?;
        player.load_file(path)?;
        println!(
            "Plasma: one decoder for {} displays ({width}x{height})",
            host.windows().len()
        );
        Ok((first.monitor().device_name.clone(), player))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn share_only_matching_crops() {
        let hd = (1920, 1080);
        let qhd = (2560, 1440);
        assert_eq!(shared_size(&[hd, qhd]), Some(qhd));
        assert_eq!(shared_size(&[qhd, hd, hd]), Some(qhd));
        assert_eq!(shared_size(&[hd, (1920, 1200)]), None);
        assert_eq!(shared_size(&[hd, (1080, 1920)]), None);
        assert_eq!(shared_size(&[hd, (0, 0)]), None);
        assert_eq!(shared_size(&[hd]), None);
        assert_eq!(shared_size(&[]), None);
    }
}
