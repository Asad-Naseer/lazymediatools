//! Placeholder description for the video tools section.

use super::{PlannedFeature, ToolPage};

pub const PAGE: ToolPage = ToolPage {
    title: "Video",
    glyph: "🎬",
    tagline: "Make large videos smaller and convert them.",
    intro: "The same local-ffmpeg approach as the image tools, aimed at video files: pick a file, name the outcome you want, and let ffmpeg do the encoding.",
    planned: &[
        PlannedFeature {
            title: "Compress to a target size",
            summary: "Set a file-size budget for a video and let ffmpeg work out the bitrate needed to land near it.",
        },
        PlannedFeature {
            title: "Convert format & codec",
            summary: "Move between containers such as MP4, MKV and WebM without memorising command-line flags.",
        },
        PlannedFeature {
            title: "Quick trims",
            summary: "Cut out a section or grab a single frame without opening a full editor.",
        },
    ],
};
