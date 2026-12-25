//! Tool sections and the metadata that drives their pages.

pub mod editor;
pub mod image;
pub mod video;

/// Human-readable application name shown in the window title and UI.
pub const APP_NAME: &str = "Lazy Media Tools";

/// Reverse-DNS identifier used for the Wayland app ID, desktop entry and AppImage.
pub const APP_ID: &str = "dev.asadn.LazyMediaTools";

/// Application version, taken from `Cargo.toml`.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// A feature planned for a section, shown on its placeholder page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannedFeature {
    pub title: &'static str,
    pub summary: &'static str,
}

/// Static description of one tool section (Image, Video, Editor).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolPage {
    pub title: &'static str,
    pub glyph: &'static str,
    pub tagline: &'static str,
    pub intro: &'static str,
    pub planned: &'static [PlannedFeature],
}

/// Top-level sections reachable from the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Home,
    Image,
    Video,
    Editor,
}

impl Section {
    pub const ALL: [Self; 4] = [Self::Home, Self::Image, Self::Video, Self::Editor];

    /// Emoji shown next to the section in the sidebar.
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Home => "🏠",
            Self::Image => image::PAGE.glyph,
            Self::Video => video::PAGE.glyph,
            Self::Editor => editor::PAGE.glyph,
        }
    }

    /// Title shown in the sidebar.
    pub const fn title(self) -> &'static str {
        match self {
            Self::Home => "Home",
            Self::Image => image::PAGE.title,
            Self::Video => video::PAGE.title,
            Self::Editor => editor::PAGE.title,
        }
    }

    /// Page description for tool sections; `None` for Home.
    pub const fn tool_page(self) -> Option<ToolPage> {
        match self {
            Self::Home => None,
            Self::Image => Some(image::PAGE),
            Self::Video => Some(video::PAGE),
            Self::Editor => Some(editor::PAGE),
        }
    }
}
