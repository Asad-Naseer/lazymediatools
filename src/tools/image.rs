//! Placeholder description for the image tools section.

use super::{PlannedFeature, ToolPage};

pub const PAGE: ToolPage = ToolPage {
    title: "Image",
    glyph: "🖼",
    tagline: "Shrink, convert and tweak photos and artwork.",
    intro: "Every job will run through the ffmpeg already installed on your machine — no uploads, no accounts, no bundled codec packs.",
    planned: &[
        PlannedFeature {
            title: "Compress to a target size",
            summary: "Pick an image and a goal (for example, shrink 25 MB down to 10 MB) and reach that budget with as little visible quality loss as possible.",
        },
        PlannedFeature {
            title: "Convert & resize",
            summary: "Switch between common formats or resize to exact dimensions.",
        },
        PlannedFeature {
            title: "Batch jobs",
            summary: "Queue several images and apply the same recipe to all of them.",
        },
    ],
};
