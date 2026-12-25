//! `--renderer`: how the interactive terminal draws. Inline is the default
//! and the terminal bruh has always had; the full-screen renderers are
//! prototypes, each its own crate, built into a binary or not.

/// The interactive terminal's renderer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Renderer {
    /// The inline terminal: native scrollback below a live region.
    #[default]
    Inline,
    /// Full screen, drawn with ratatui and tachyonfx.
    FullscreenTachyonfx,
    /// Full screen, drawn with iocraft.
    FullscreenIocraft,
}

impl Renderer {
    /// The renderer `value` names, as `--renderer` takes it.
    pub(crate) fn parse(value: &str) -> anyhow::Result<Self> {
        <Self as clap::ValueEnum>::from_str(value, false).map_err(|_| {
            anyhow::anyhow!(
                "unknown renderer `{value}`; choose inline, fullscreen-tachyonfx or fullscreen-iocraft"
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Renderer;

    #[test]
    fn renderer_names_parse_and_unknown_ones_are_refused() {
        assert_eq!(Renderer::parse("inline").unwrap(), Renderer::Inline);
        assert_eq!(
            Renderer::parse("fullscreen-tachyonfx").unwrap(),
            Renderer::FullscreenTachyonfx
        );
        assert_eq!(
            Renderer::parse("fullscreen-iocraft").unwrap(),
            Renderer::FullscreenIocraft
        );
        assert!(Renderer::parse("fullscreen").is_err());
    }
}
