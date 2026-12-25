//! Placeholder description for the minimal video editor section.

use super::{PlannedFeature, ToolPage};

pub const PAGE: ToolPage = ToolPage {
    title: "Editor",
    glyph: "✂",
    tagline: "A deliberately minimal video editor.",
    intro: "A small, focused timeline for cutting and joining clips — not a replacement for a full non-linear editor.",
    planned: &[
        PlannedFeature {
            title: "Clip timeline",
            summary: "Lay out a handful of clips in order and see exactly what will be exported.",
        },
        PlannedFeature {
            title: "Trim & reorder",
            summary: "Set in and out points and rearrange clips with a few clicks.",
        },
        PlannedFeature {
            title: "Single-pass export",
            summary: "Render the timeline through ffmpeg with a short, predictable set of options.",
        },
    ],
};
