//! Which version of a video `dl --video-quality` downloads.

use tdl_protocol::{MediaSummary, MessageSummary};

use super::DownloadSummary;
use crate::services::mime::ext_for_mime;
use crate::services::{media_display_name, retry_rpc};
use crate::{CancelToken, EngineError, EngineHandle};

/// Telegram can ask clients to ignore the converted versions.
pub(super) async fn can_choose(
    engine: &EngineHandle,
    summary: &mut DownloadSummary,
    cancel: &CancelToken,
) -> Result<bool, EngineError> {
    let config = retry_rpc(engine, None, cancel, || engine.backend().app_config_hints()).await?;
    if config.video_ignore_alt_documents {
        let warning =
            "Telegram has turned off other video qualities; downloading the original videos";
        engine.bus().warn(warning.to_owned());
        summary.warnings.push(warning);
    }
    Ok(!config.video_ignore_alt_documents)
}

/// Makes the version of the video that fits `quality` best the media of `msg`: the highest
/// one that is not above it, or else the lowest. A converted version gets its own file name.
pub(super) fn choose(msg: &mut MessageSummary, quality: u32) {
    let Some(original) = &msg.media else { return };
    // The first of equal versions wins, so the original comes first.
    let best = std::iter::once(original)
        .chain(&msg.alt_videos)
        .min_by_key(|video| {
            let height = short_edge(video);
            (
                height == 0,
                height > quality,
                height.abs_diff(quality),
                video.size.unwrap_or(u64::MAX),
            )
        });
    let Some(best) = best.filter(|video| *video != original) else {
        return;
    };
    let name = media_display_name(msg);
    let stem = name.rsplit_once('.').map_or(&*name, |(stem, _)| stem);
    let ext = ext_for_mime(best.mime_type.as_deref().unwrap_or_default());
    let mut best = best.clone();
    // At the start, because `filenamify` cuts off the end of a long name.
    best.file_name = Some(format!("{}p_{stem}{ext}", short_edge(&best)));
    msg.media = Some(best);
}

/// The number in names such as 720p, for landscape and portrait videos.
fn short_edge(video: &MediaSummary) -> u32 {
    video
        .video_meta
        .as_ref()
        .and_then(|meta| u32::try_from(meta.width.min(meta.height)).ok())
        .unwrap_or_default()
}
